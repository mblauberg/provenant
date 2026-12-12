//! Worktree creation, listing, removal and ref pruning.
use super::custody::{admitted_writer_guard, guard_destructive_worktree, live_writer_holder};
use super::*;
use provenant_records::custody::{Subject as CustodySubject, SubjectKind};
use provenant_records::warning::{BRANCH_BEHIND_BASE, Warning, warn};
use std::path::Component;

/// An existing branch behind its declared `--base` is reused at its current
/// tip. `--base` is only the merge target; it never resets the branch. Emit the
/// one typed warning that names both commits so the operator can merge the base
/// before landing.
/// Spec: docs/specs/run.md#lane-git-and-import
fn branch_behind_base_warning(
    branch: &str,
    head: GitOid,
    base: GitOid,
    missing: Option<u64>,
) -> String {
    let behind = missing.map_or_else(
        || format!("branch {branch} does not contain base {base}"),
        |count| format!("branch {branch} is {count} commits behind {base}"),
    );
    let message = format!(
        "branch {branch} at {head} does not contain base {base}; {behind}; reusing the branch at {head} with {base} as its merge target; the lane may merge it"
    );
    warn(
        Warning::new(
            BRANCH_BEHIND_BASE,
            message.clone(),
            provenant_records::warning::detected_source(BRANCH_BEHIND_BASE),
        )
        .subject(branch.to_owned())
        .source(provenant_records::Source {
            layer: provenant_records::Layer::Detected,
            origin: Some(format!("git base {base}")),
        })
        .next_step(provenant_records::command_result::NextStep::condition(
            "merge the base into the branch before landing",
        )),
    );
    message
}

/// Credential and Git roots may never be carried into a writer checkout.
pub fn writer_edit_is_protected(path: &str) -> bool {
    const ROOTS: &[&str] = &[
        ".git",
        ".ssh",
        ".gnupg",
        ".aws",
        ".config",
        ".kube",
        ".docker",
        ".npmrc",
        ".netrc",
        ".env",
        "credentials",
        "id_rsa",
        "id_ed25519",
    ];
    let normalized = path.replace('\\', "/");
    let first = normalized
        .trim_start_matches("./")
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    ROOTS
        .iter()
        .any(|root| first == *root || first.starts_with(&format!("{root}.")))
}

/// Whether an unchanged checkout may retain ordinary edits during binding.
#[derive(Clone, Copy)]
pub enum WriterEdits {
    Refuse,
    ContinueInPlace,
}

/// Advance a free, registered linked worktree to a pinned descendant commit.
/// An actual advance holds exclusive occupancy and refuses local edits,
/// divergence and ignored files that would be overwritten. An already
/// satisfied pin observes the checkout without excluding its shared holders.
pub fn fast_forward(
    context: &WorktreeContext<'_>,
    path: &Path,
    head: GitOid,
    edits: WriterEdits,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    validate_binding(context)?;
    context.repo.revalidate()?;
    let path = canonicalize(path)?;
    if context
        .layout
        .project()
        .map(canonicalize)
        .transpose()?
        .as_ref()
        == Some(&path)
    {
        return Err(WorktreeError::Primary);
    }
    let entries = context.facts.fresh_inventory(context, cancel)?;
    let entry = entries
        .iter()
        .find(|entry| canonicalize(&entry.path).ok().as_ref() == Some(&path))
        .ok_or(WorktreeError::NotFound)?;
    let branch = entry.branch.as_ref().ok_or(WorktreeError::InvalidRequest)?;
    let entry_head = entry.head.ok_or(WorktreeError::InvalidOutput)?;
    let canonical = canonicalize(&entry.path)?;
    // Observing an already satisfied pin has no checkout effect when another
    // occupancy holder is live. Shared holders may keep editing or committing;
    // without a live holder, ordinary reuse must verify cleanliness under exclusive custody.
    if !entry.locked
        && !entry.prunable
        && (entry_head == head || is_ancestor(context, head, entry_head, cancel)?)
        && disk_writer_state(context.project_state, &canonical) == Occupancy::Held
    {
        let tree = verify_worktree(context.repo, &path)?;
        tree.repo().revalidate_identity()?;
        check_writer_terminal(tree.repo())?;
        return Ok(());
    }
    // Inventory is advisory until this worktree's writer custody is held.
    let locked = lock_worktree_for_launch(context, entry, cancel)?;
    let fresh = context.facts.fresh_inventory(context, cancel)?;
    let current = matching_worktree(&fresh, branch, context.layout.project())?
        .ok_or(WorktreeError::IdentityChanged)?;
    let current_head = current.head.ok_or(WorktreeError::InvalidOutput)?;
    if canonicalize(&current.path)? != path
        || current_head != entry_head
        || current.locked
        || current.prunable
    {
        return Err(WorktreeError::IdentityChanged);
    }
    let repo = locked.verified.repo();
    match worktree_cleanliness_at(context, repo, cancel)? {
        WorktreeCleanliness::Clean | WorktreeCleanliness::Ignored => {}
        WorktreeCleanliness::Dirty(_, false)
            if matches!(edits, WriterEdits::ContinueInPlace) && current_head == head =>
        {
            repo.revalidate()?;
            if context.facts.checkout_head(context, repo, cancel)? != current_head {
                return Err(WorktreeError::IdentityChanged);
            }
            return Ok(());
        }
        WorktreeCleanliness::Dirty(paths, _) => return Err(WorktreeError::Dirty(paths)),
        WorktreeCleanliness::GitOperationInProgress => {
            return Err(WorktreeError::GitOperationInProgress);
        }
        WorktreeCleanliness::Unknown => return Err(WorktreeError::UnknownWriter),
    }
    // A retry or fallback writer resumes in a checkout that already holds work
    // committed past the pin; that descendant of the pin is not a divergence.
    if current_head != head && is_ancestor(context, head, current_head, cancel)? {
        return Ok(());
    }
    if !is_ancestor(context, current_head, head, cancel)? {
        return Err(WorktreeError::SourceDiverged {
            current: current_head,
            target: head,
        });
    }
    repo.revalidate()?;
    let actual = context.facts.checkout_head(context, repo, cancel);
    match actual {
        Ok(actual) if actual == current_head => {}
        Ok(_) | Err(WorktreeError::NotFound) => return Err(WorktreeError::IdentityChanged),
        Err(error) => return Err(error),
    }
    if current_head != head {
        let _ = context.facts.take_inventory(context);
        context.workers.invalidate();
        let outcome = execute_git_mutation(
            context.executor,
            repo,
            context.utility,
            GitMutation::FastForward { head },
            context.mutation_budget,
            cancel,
        )?;
        if exit_code(&outcome)? != 0 {
            return Err(WorktreeError::SourceAdvanceFailed { target: head });
        }
    }
    repo.revalidate()?;
    check_writer_terminal(repo)?;
    let actual = context.facts.checkout_head(context, repo, cancel);
    match actual {
        Ok(actual) if actual == head => {}
        Ok(_) | Err(WorktreeError::NotFound) => return Err(WorktreeError::IdentityChanged),
        Err(error) => return Err(error),
    }
    Ok(())
}

/// Bounded, unpaged repository-scoped worktree inventory.
pub fn list(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    list_streaming(context, cancel, |_, _| {})
}

/// List using this command's advisory inventory snapshot where available.
/// Any mutation still rechecks the inventory under custody.
pub fn list_cached(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    list_impl(context, cancel, |_, _| {}, true, true, None, |_, _| true)
}

/// Report the inventory size before the census and each completed row after
/// its normal checks. A caller can retain these advisory rows if its deadline
/// expires; the complete inventory still follows the ordinary safety path.
pub fn list_streaming(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
    report: impl FnMut(usize, Option<&WorktreeInfo>),
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    list_impl(context, cancel, report, true, false, None, |_, _| true)
}

/// Inventory for GC. Cleanliness is checked only for candidates after the
/// policy and custody checks, rather than running Git in every checkout.
pub fn list_for_gc(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    list_for_gc_matching(context, cancel, |_, _| true)
}

/// Preview bounds process census; a timeout leaves custody unknown.
pub fn list_for_gc_preview(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    let started = context.clock.mono_now().as_micros();
    let within_budget = || context.clock.mono_now().as_micros().saturating_sub(started) < 2_000_000;
    list_impl(
        context,
        cancel,
        |_, _| {},
        false,
        false,
        Some(&within_budget),
        |_, _| true,
    )
}

/// Selected entries for an advisory read. The census and the listing stop when
/// `cancel` does, so the result may be partial; no checkout runs Git here.
pub fn list_advisory(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
    matches: impl Fn(&Path, Option<&str>) -> bool,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    let keep_going = || !cancel.is_cancelled();
    list_impl(
        context,
        cancel,
        |_, _| {},
        false,
        false,
        Some(&keep_going),
        matches,
    )
}

/// Read registration and custody only for selected inventory entries. The
/// predicate runs on Git's registration before opening any checkout.
pub fn list_for_gc_matching(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
    matches: impl Fn(&Path, Option<&str>) -> bool,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    list_impl(context, cancel, |_, _| {}, false, false, None, matches)
}

fn list_impl(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
    mut report: impl FnMut(usize, Option<&WorktreeInfo>),
    eager_git: bool,
    reuse_inventory: bool,
    census_bound: Option<&dyn Fn() -> bool>,
    matches: impl Fn(&Path, Option<&str>) -> bool,
) -> Result<Vec<WorktreeInfo>, WorktreeError> {
    validate_binding(context)?;
    // Git's worktree registry and refs use their own lock files. Capture a
    // consistent inventory without serialising unrelated repository work.
    context.repo.revalidate()?;
    let entries = match reuse_inventory
        .then(|| context.facts.cached_inventory(context))
        .flatten()
    {
        Some(entries) => entries,
        None => context.facts.capture_inventory(context, cancel)?,
    };
    // A stale Git registration must not hide the remaining worktrees from GC.
    let candidates: Vec<_> = entries
        .iter()
        .filter(|entry| !entry.bare)
        .filter(|entry| {
            matches(
                &entry.path,
                entry.branch.as_ref().map(|branch| branch.as_str()),
            )
        })
        .filter_map(|entry| canonicalize(&entry.path).ok().map(|path| (path, entry)))
        .collect();
    let total = candidates.len();
    report(total, None);
    let roots: Vec<_> = candidates.iter().map(|(path, _)| path.clone()).collect();
    let worker_evidence = if let Some(within_budget) = census_bound {
        let (states, details) = context
            .workers
            .observe_roots_while(&roots, within_budget)
            .unwrap_or_else(|| {
                (
                    roots
                        .iter()
                        .map(|root| {
                            (
                                root.clone(),
                                Occupancy::census_unknown(root.clone(), "preview census timed out"),
                            )
                        })
                        .collect(),
                    Default::default(),
                )
            });
        WorkerEvidence {
            states,
            details,
            ..Default::default()
        }
    } else {
        context.workers.observe_evidence(&roots, false)
    };
    let primary = context.layout.project().map(canonicalize).transpose()?;
    let mut result = Vec::with_capacity(candidates.len());
    for (path, entry) in candidates {
        // A bounded listing is a read for display: what is left is not worth
        // verifying once its caller has stopped waiting.
        if census_bound.is_some() && cancel.is_cancelled() {
            break;
        }
        let head = entry.head.ok_or(WorktreeError::InvalidOutput)?;
        let branch_text = entry
            .branch
            .as_ref()
            .map(|branch| branch.as_str().to_owned());
        let observed = worker_evidence
            .states
            .get(&path)
            .cloned()
            .unwrap_or_else(|| {
                Occupancy::census_unknown(path.clone(), context.workers.incomplete_census_detail())
            });
        let mut owner = Err("worktree registration could not be verified".to_owned());
        let mut owner_evidence = None;
        let mut registration_evidence = None;
        let is_primary = primary.as_ref().is_some_and(|primary| path == *primary);
        let (dirty, disk, registration_unknown) = if is_primary {
            owner = Ok(None);
            (
                if eager_git {
                    worktree_dirty_at(context, context.repo, cancel)
                        .unwrap_or(WorktreeCondition::Unknown)
                } else {
                    WorktreeCondition::Unknown
                },
                Occupancy::custody_unknown(path.clone(), "primary custody was not observed"),
                true,
            )
        } else {
            // GC only reads registration and custody here. Its candidate paths
            // probe their own Git configuration before running Git or
            // mutating anything; probing every unrelated tree is costly.
            let verified = if eager_git {
                verify_probed_worktree(context, &path, cancel)
            } else {
                verify_worktree(context.repo, &path).map_err(WorktreeError::from)
            };
            match verified {
                Ok(worktree) => {
                    owner = match load_owner(&worktree) {
                        Ok(record) => Ok(record),
                        Err(error) => {
                            let evidence = format!("owner record could not be read: {error}");
                            owner_evidence = Some(evidence.clone());
                            Err(evidence)
                        }
                    };
                    let disk = if entry.locked || entry.prunable {
                        Occupancy::custody_unknown(
                            path.clone(),
                            "Git registration is locked or prunable",
                        )
                    } else {
                        disk_writer_state(context.project_state, &path)
                    };
                    (
                        if eager_git {
                            worktree_dirty_at(context, worktree.repo(), cancel)
                                .unwrap_or(WorktreeCondition::Unknown)
                        } else {
                            WorktreeCondition::Unknown
                        },
                        disk.clone(),
                        entry.locked
                            || entry.prunable
                            || matches!(&disk, Occupancy::Unknown { .. }),
                    )
                }
                Err(error) => {
                    registration_evidence = Some(format!("worktree verification failed: {error}"));
                    (
                        WorktreeCondition::Unknown,
                        Occupancy::custody_unknown(
                            path.clone(),
                            "worktree registration could not be verified",
                        ),
                        true,
                    )
                }
            }
        };
        let occupancy = if matches!(&disk, Occupancy::Held) {
            Occupancy::Held
        } else if registration_unknown || owner_evidence.is_some() {
            let evidence = if entry.locked {
                "Git marks the worktree locked".to_owned()
            } else if entry.prunable {
                "Git marks the worktree prunable".to_owned()
            } else {
                owner_evidence
                    .or(registration_evidence)
                    .or_else(|| match &disk {
                        Occupancy::Unknown { evidence, .. } => Some(evidence.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| {
                        "worktree registration or writer custody could not be verified".to_owned()
                    })
            };
            Occupancy::Unknown {
                scope: path.clone(),
                evidence,
                source: OccupancyUnknownSource::Custody,
            }
        } else {
            match observed {
                Occupancy::Available => Occupancy::Available,
                Occupancy::Held => Occupancy::census_unknown(
                    path.clone(),
                    "census reported contention without a held writer lease",
                ),
                Occupancy::Observed { process } => Occupancy::Observed {
                    process: process
                        .or_else(|| worker_evidence.holders.get(&path).cloned())
                        .or_else(|| {
                            census_bound
                                .is_none()
                                .then(|| context.workers.live_process(&path))
                                .flatten()
                        }),
                },
                Occupancy::Unknown { evidence, .. } => Occupancy::census_unknown(
                    path.clone(),
                    worker_evidence
                        .details
                        .get(&path)
                        .cloned()
                        .unwrap_or(evidence),
                ),
            }
        };
        let info = WorktreeInfo {
            warnings: Vec::new(),
            path,
            branch: branch_text,
            head,
            dirty,
            occupancy,
            owner,
            primary: is_primary,
            lane: None,
            attempt: None,
            base: None,
            reused: false,
        }
        .with_owner_identity();
        report(total, Some(&info));
        result.push(info);
    }
    Ok(result)
}

/// Create a clean linked checkout at a pinned commit. The destination's
/// custody is acquired before registration and collision checks. Failed
/// verification after Git succeeds leaves a visible tree for inspection.
pub fn create(
    context: &WorktreeContext<'_>,
    request: WorktreeCreate,
    cancel: &CancelToken,
) -> Result<WorktreeInfo, WorktreeError> {
    let (branch, warning) = setup::branch_name(context, &request.branch, cancel);
    let request = WorktreeCreate { branch, ..request };
    create_with_default(
        context,
        request,
        cancel,
        None,
        warning.into_iter().collect(),
    )
}

/// Fetch a remote branch when no local branch exists and return its exact tip.
/// The fetch names the full remote ref, independent of configured refspecs.
pub fn fetch_remote_branch_tip(
    context: &WorktreeContext<'_>,
    name: &str,
    cancel: &CancelToken,
    remote: Option<&provenant_config::RemoteName>,
) -> Result<Option<GitOid>, WorktreeError> {
    let branch = GitRefName::branch(name).map_err(|_| WorktreeError::InvalidRequest)?;
    if read_branch_tips(context, cancel)?.contains_key(&branch) {
        return Ok(None);
    }
    let Some(remote) = remote else {
        return Ok(None);
    };
    let remote = crate::utility::fetch_missing_remote_branch(
        context.executor,
        context.repo,
        context.utility,
        context.home,
        &format!("{remote}/{name}"),
        context.mutation_budget,
        cancel,
    )
    .map_err(|_| WorktreeError::RemoteOnlyBranch {
        branch: name.to_owned(),
    })?;
    match remote {
        crate::utility::RemoteBase::Found(tip) => Ok(Some(tip)),
        crate::utility::RemoteBase::NotRemote | crate::utility::RemoteBase::Missing => Ok(None),
    }
}

fn open_or_create_layout_directory(
    root: &Directory,
    relative: &Path,
    create: bool,
    device: u64,
) -> Result<Directory, WorktreeError> {
    // A worktree declared directly under an outside root has no tail to walk;
    // the root itself is the allocation's parent directory.
    if relative.as_os_str().is_empty() {
        return Ok(root.try_clone()?);
    }
    let mut current: Option<Directory> = None;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(WorktreeError::InvalidRequest);
        };
        let parent = current.as_ref().unwrap_or(root);
        let child = match parent.open_verified_directory(name) {
            Ok(child) => child,
            Err(error) if error.is_not_found() && create => {
                match parent.mkdir(name, 0o700) {
                    Ok(()) => parent.sync()?,
                    Err(error) if error.is_exists() => {}
                    Err(error) => return Err(error.into()),
                }
                parent.open_verified_directory(name)?
            }
            Err(error) => return Err(error.into()),
        };
        let identity = child.metadata()?;
        if identity.uid != provenant_os::fs::effective_uid()
            || identity.mode & 0o022 != 0
            || identity.device != device
        {
            return Err(WorktreeError::UnknownWriter);
        }
        current = Some(child);
    }
    current.ok_or(WorktreeError::InvalidRequest)
}

/// Reuse a clean registered checkout already at the managed path when it
/// matches the request. Every conflict names the path and branch so a caller
/// can tell which checkout to inspect instead of seeing a generic invalid
/// request.
fn reuse_existing_worktree(
    context: &WorktreeContext<'_>,
    request: &WorktreeCreate,
    branch: &GitRefName,
    target: &Path,
    entries: &[GitWorktree],
    cancel: &CancelToken,
    mut warnings: Vec<String>,
) -> Result<WorktreeInfo, WorktreeError> {
    let conflict = |reason: String| WorktreeError::WorktreeExists {
        path: target.to_path_buf(),
        branch: request.branch.clone(),
        reason,
    };
    let entry = entries
        .iter()
        .find(|entry| canonicalize(&entry.path).ok().as_deref() == Some(target))
        .ok_or_else(|| conflict("the path is not a registered worktree".to_owned()))?;
    if entry.bare || entry.locked || entry.prunable {
        return Err(conflict(
            "the Git registration is bare, locked or prunable".to_owned(),
        ));
    }
    if entry.branch.as_ref() != Some(branch) {
        let found = entry
            .branch
            .as_ref()
            .map_or_else(|| "no branch".to_owned(), |found| found.as_str().to_owned());
        return Err(conflict(format!("the checkout is on {found}")));
    }
    let head = entry
        .head
        .ok_or_else(|| conflict("the checkout has no HEAD".to_owned()))?;
    if let Some(base) = request.base.as_deref() {
        let base_oid = pin_revision(context, context.facts, base, cancel)?;
        // Admission on an occupied path must match a free path: a branch behind
        // its base is reused at its own tip with an advisory, and only a base
        // from an unrelated history cannot name a merge target.
        match base_relation(context, base_oid, head, cancel)? {
            BaseRelation::Contains => {}
            BaseRelation::Behind { missing } => {
                warnings.push(branch_behind_base_warning(
                    &request.branch,
                    head,
                    base_oid,
                    missing,
                ));
            }
            BaseRelation::Unrelated => {
                return Err(WorktreeError::UnrelatedBase(Box::new(
                    UnrelatedBaseRefusal {
                        branch: request.branch.clone(),
                        head,
                        base: base.to_owned(),
                        base_oid,
                    },
                )));
            }
        }
    }
    let verified = verify_probed_worktree(context, &entry.path, cancel)?;
    let dirty = worktree_dirty_at(context, verified.repo(), cancel)?;
    // Ignored files (build output) are not uncommitted work and do not block reuse.
    if !matches!(dirty, WorktreeCondition::Clean | WorktreeCondition::Ignored) {
        let condition = match dirty {
            WorktreeCondition::Dirty => "has uncommitted changes",
            WorktreeCondition::GitOperationInProgress => "has a Git operation in progress",
            WorktreeCondition::Unknown | WorktreeCondition::Clean | WorktreeCondition::Ignored => {
                "has unknown cleanliness"
            }
        };
        return Err(conflict(format!("the checkout {condition}")));
    }
    let path = canonicalize(&entry.path)?;
    let owner =
        load_owner(&verified).map_err(|error| format!("owner record could not be read: {error}"));
    let worker = context.workers.observe_roots(std::slice::from_ref(&path));
    let writer = worker.get(&path).cloned().unwrap_or_else(|| {
        Occupancy::census_unknown(path.clone(), context.workers.incomplete_census_detail())
    });
    warnings.push(format!(
        "reusing the existing worktree for branch {}; no new checkout was created",
        branch.as_str()
    ));
    let occupancy = combine_occupancy(&path, Occupancy::Available, writer);
    Ok(WorktreeInfo {
        warnings,
        path,
        branch: Some(branch.as_str().to_owned()),
        head,
        dirty,
        owner,
        primary: false,
        reused: true,
        occupancy,
        lane: None,
        attempt: None,
        base: None,
    }
    .with_owner_identity())
}

/// The repository's remotes, longest name first. Git itself names the configured
/// remotes so includes, section case and quoted names follow Git's own view; a
/// store with no configured remote falls back to tracking directories that hold
/// a ref. Only one of those names may split a `refs/remotes/` ref into a remote
/// and a branch: a name containing `/` is a valid remote, so every slash is not a
/// possible boundary. A longer name is tried first so `a/b` wins over `a`.
/// Spec: docs/specs/run-git.md#worktrees-and-refs
fn configured_remote_names(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<Vec<String>, WorktreeError> {
    let read = GitRead::RemoteNames;
    let command = read.command_label();
    let outcome = run_git(context, context.repo, read, cancel)?;
    require_exit(&command, &outcome, &[0])?;
    let mut remotes: Vec<String> = String::from_utf8_lossy(&outcome.stdout.bytes)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if remotes.is_empty() {
        let git = match context.layout.project() {
            Some(project) => provenant_config::ForgeGit::new(project),
            None => provenant_config::ForgeGit::bare(context.layout.root()),
        }
        .map_err(|error| WorktreeError::PortConfiguration(std::io::Error::other(error)))?;
        remotes = git.remotes();
    }
    remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
    Ok(remotes)
}

fn create_with_default(
    context: &WorktreeContext<'_>,
    request: WorktreeCreate,
    cancel: &CancelToken,
    default: Option<(GitOid, Vec<String>)>,
    naming_warnings: Vec<String>,
) -> Result<WorktreeInfo, WorktreeError> {
    validate_binding(context)?;
    let branch = GitRefName::branch(&request.branch).map_err(|_| WorktreeError::InvalidRequest)?;
    let facts = context.facts;
    // Reopen the verified repository before using configuration snapshots.
    // Git replaces config atomically and locks each ref/registration mutation,
    // so independent worktree creation can proceed in parallel.
    context.repo.revalidate_identity()?;
    let repo = context.utility.open_repo(
        context.executor,
        context.repo.root_path(),
        context.utility_budget,
        cancel,
    )?;
    if !repo
        .common_identity()
        .same_identity(&context.repo.common_identity())
    {
        return Err(RepoError::IdentityChanged.into());
    }
    let context = &WorktreeContext {
        repo: &repo,
        ..*context
    };
    context.repo.revalidate()?;

    // Derive the allocation before observing branch or registration state, then
    // take its exclusive custody before any check that decides whether it is
    // free. A second creator must recheck only after the first releases it.
    let current = context
        .project_state
        .current_path()
        .map_err(|_| WorktreeError::InvalidRequest)?;
    let state = current
        .parent()
        .and_then(Path::parent)
        .ok_or(WorktreeError::InvalidRequest)?;
    let ports = provenant_config::PortTable::read_for(context.layout.project(), state)
        .map_err(WorktreeError::PortConfiguration)?;
    let target_relative = ports
        .managed_writer_path(&request.branch)
        .map_err(WorktreeError::PortConfiguration)?;
    // A declared root may be absolute or parent-relative. Its allocation then
    // lives outside the checkout anchor, so open that root as its own anchor
    // and create the template tail beneath it. The default relative root keeps
    // the device-checked walk from the layout anchor.
    let outside = target_relative.is_absolute()
        || target_relative
            .components()
            .any(|component| matches!(component, Component::ParentDir));
    let (allocation, parent_relative, path_name, target) = if outside {
        let (anchor_path, tail) = ports
            .worktree_layout
            .allocation_for(context.layout.root(), &request.branch)
            .map_err(WorktreeError::PortConfiguration)?;
        let anchor_path = canonicalize(&anchor_path).map_err(|_| WorktreeError::InvalidRequest)?;
        let allocation = Directory::open_anchor(&anchor_path)?;
        let parent_relative = tail
            .parent()
            .ok_or(WorktreeError::InvalidRequest)?
            .to_path_buf();
        let path_name = tail
            .file_name()
            .ok_or(WorktreeError::InvalidRequest)?
            .to_os_string();
        let target = allocation.current_path()?.join(&tail);
        (allocation, parent_relative, path_name, target)
    } else {
        let parent_relative = target_relative
            .parent()
            .ok_or(WorktreeError::InvalidRequest)?
            .to_path_buf();
        let path_name = target_relative
            .file_name()
            .ok_or(WorktreeError::InvalidRequest)?
            .to_os_string();
        let target = context.layout.root().join(&target_relative);
        (
            context.layout.directory().try_clone()?,
            parent_relative,
            path_name,
            target,
        )
    };
    let layout_device = allocation.metadata()?.device;
    let worktree_parent =
        open_or_create_layout_directory(&allocation, &parent_relative, true, layout_device)?;
    let parent_identity = worktree_parent.metadata()?;
    // A held writer lease is a sharing decision, not an unconditional refusal.
    // `admit_writer` proceeds with a typed warning under allow/warn and only
    // refuses under an explicit configured or owner-set `refuse`.
    let _writer = admitted_writer_guard(context, &target)?;
    context.repo.revalidate()?;
    let named_parent =
        open_or_create_layout_directory(&allocation, &parent_relative, false, layout_device)?;
    if !parent_identity.same_identity(&named_parent.metadata()?) {
        return Err(WorktreeError::UnknownWriter);
    }
    let path_exists = match worktree_parent.metadata_at(&path_name, false) {
        Ok(_) => true,
        Err(error) if error.is_not_found() => false,
        Err(_) => return Err(WorktreeError::UnknownWriter),
    };
    let entries = context.facts.fresh_inventory(context, cancel)?;
    if path_exists {
        return reuse_existing_worktree(
            context,
            &request,
            &branch,
            &target,
            &entries,
            cancel,
            naming_warnings,
        );
    }
    for (path, _) in canonical_worktree_paths(&entries)? {
        if path == target {
            return Err(WorktreeError::UnknownWriter);
        }
    }
    // A declared `--base` is the merge target for an existing branch, never a
    // reset. Pin it once so the behind-base warning and the recorded base agree.
    // Spec: docs/specs/run.md#lane-git-and-import
    let requested_base = request
        .base
        .as_deref()
        .map(|base| pin_revision(context, facts, base, cancel))
        .transpose()?;
    let checked_out = entries
        .iter()
        .filter(|entry| !entry.prunable)
        .find(|entry| entry.branch.as_ref() == Some(&branch));
    if let Some(entry) = checked_out {
        let head = entry.head.ok_or(WorktreeError::InvalidOutput)?;
        if let Some(base) = requested_base
            && let BaseRelation::Behind { missing } = base_relation(context, base, head, cancel)?
        {
            branch_behind_base_warning(&request.branch, head, base, missing);
        }
        return Err(WorktreeError::CheckedOut);
    }
    if entries
        .iter()
        .any(|entry| entry.prunable && entry.branch.as_ref() == Some(&branch))
    {
        return Err(WorktreeError::StaleRegistration);
    }
    let branch_tips = read_branch_tips(context, cancel)?;
    let existing = branch_tips.get(&branch).copied();
    let mut behind_base = None;
    if let Some(existing_head) = existing
        && let Some((base_text, base)) = request.base.as_deref().zip(requested_base)
    {
        match base_relation(context, base, existing_head, cancel)? {
            BaseRelation::Contains => {}
            BaseRelation::Behind { missing } => {
                behind_base = Some(branch_behind_base_warning(
                    &request.branch,
                    existing_head,
                    base,
                    missing,
                ));
            }
            BaseRelation::Unrelated => {
                return Err(WorktreeError::UnrelatedBase(Box::new(
                    UnrelatedBaseRefusal {
                        branch: request.branch.clone(),
                        head: existing_head,
                        base: base_text.to_owned(),
                        base_oid: base,
                    },
                )));
            }
        }
    }
    let create_branch = existing.is_none();
    if create_branch && request.base.is_none() && default.is_none() {
        // Network discovery does not own Git mutations. Re-enter all
        // inventory, collision and branch checks after it completes, retaining
        // only the exact commit the remote fetch proved.
        // Network discovery does not need to hold this worktree's custody.
        // The recursive call reacquires it before repeating every collision check.
        drop(_writer);
        // The one remote for this creation, resolved here and passed down. An
        // absent remote is an absence, not an `origin` guess.
        // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
        let forge_remote = super::forge_remote(context)?;
        let default = default_creation_base(context, facts, cancel, forge_remote.as_ref())?;
        return create_with_default(context, request, cancel, Some(default), naming_warnings);
    }

    if create_branch {
        let remote_tips = read_ref_tips(context, context.repo, GitRead::RemoteBranchTips, cancel)?;
        let remotes = configured_remote_names(context, cancel)?;
        for name in branch_tips.keys().chain(remote_tips.keys()) {
            let text = name.as_str();
            let local_collision = text
                .strip_prefix("refs/heads/")
                .is_some_and(|candidate| provenant_core::refs_collide(&request.branch, candidate));
            // Only a configured remote defines a remote/branch boundary; an
            // invented alias from an intermediate slash is not a remote. Remotes
            // are longest first, so the first match is the one Git would use.
            let remote_collision = text.strip_prefix("refs/remotes/").is_some_and(|rest| {
                remotes
                    .iter()
                    .find_map(|remote| {
                        rest.strip_prefix(remote.as_str())
                            .and_then(|rest| rest.strip_prefix('/'))
                    })
                    .is_some_and(|candidate| {
                        provenant_core::refs_collide(&request.branch, candidate)
                    })
            });
            if local_collision || remote_collision {
                return Err(WorktreeError::BranchCollision {
                    existing: text.to_owned(),
                });
            }
        }
    }
    let base = if let Some(existing) = existing {
        existing
    } else if let Some(base) = requested_base {
        base
    } else {
        default.as_ref().ok_or(WorktreeError::InvalidRequest)?.0
    };
    let common_head = common_head(context, facts, cancel)?;
    if let Err(cause) = execute_mutation(
        context,
        GitMutation::WorktreeAdd {
            branch: branch.clone(),
            base: create_branch.then_some(base),
            path: target.clone(),
            create_branch,
        },
        cancel,
    ) {
        let artifacts_absent = failed_add_artifacts_absent(
            context,
            &target,
            create_branch.then_some((&branch, base)),
            cancel,
        );
        return Err(WorktreeError::CreateFailed {
            cause: Box::new(cause),
            artifacts_absent,
        });
    }
    // Creating a linked worktree must leave the primary's HEAD, branch or
    // detached, exactly as it was (#1331). A hook or race that moved it is
    // reported rather than hidden; the worktree stays for the operator.
    if common_head != self::common_head(context, facts, cancel)? {
        return Err(WorktreeError::PrimaryMoved);
    }
    context.repo.revalidate()?;
    let fresh = context.facts.fresh_inventory(context, cancel)?;
    let entry = fresh
        .iter()
        .find(|entry| canonicalize(&entry.path).ok().as_deref() == Some(target.as_path()))
        .ok_or(WorktreeError::RegistrationUnconfirmed)?;
    let entry_head = entry.head.ok_or(WorktreeError::RegistrationUnconfirmed)?;
    if entry.branch.as_ref() != Some(&branch)
        || entry_head != base
        || entry.locked
        || entry.prunable
    {
        return Err(WorktreeError::RegistrationUnconfirmed);
    }
    let verified = verify_probed_worktree(context, &entry.path, cancel)?;
    if worktree_dirty_at(context, verified.repo(), cancel)? != WorktreeCondition::Clean {
        return Err(WorktreeError::RegistrationUnconfirmed);
    }
    acquire_worktree_subject(verified.repo())?;
    let creation_record = owner::record_creation(&verified);
    // Release the verified checkout descriptors before allowing a sibling
    // launcher to inspect this newly created worktree.
    drop(verified);
    // Git locks the ref mutation itself. A sibling may create another branch
    // here; a failed ownership record leaves this branch unobserved, which
    // only ever retains it.
    let mut warnings = naming_warnings;
    if let Some(message) = behind_base {
        warnings.push(message);
    }
    if let Err(error) = creation_record {
        warnings.push(format!(
            "could not record worktree creation: {error}; it is retained as foreign"
        ));
    }
    if create_branch && request.base.is_none() {
        warnings.extend(default.map_or_else(Vec::new, |(_, warnings)| warnings));
    }
    if let Err(error) = refs::record_local_branch(context, &branch, base, create_branch, cancel) {
        warnings.push(format!(
            "could not record ownership of {}: {error}; it is retained as unobserved",
            branch.as_str()
        ));
    }
    // The mutation and registration checks are complete. The configured setup
    // command ran after this path appeared, and an unrelated process could
    // enter at any time, so path absence before creation cannot prove current
    // non-occupancy. Keep that observation explicitly unknown rather than
    // spending launch time on a host-wide census. Process occupancy remains
    // advisory; writer custody is decided by the slot and retained fences.
    warnings.extend(setup::run(context, &target, branch.as_str(), cancel));
    // Setup may leave build output or local edits; report those honestly
    // without turning an advisory setup failure into a creation refusal.
    let dirty = verify_probed_worktree(context, &target, cancel)
        .and_then(|tree| worktree_dirty_at(context, tree.repo(), cancel))
        .unwrap_or(WorktreeCondition::Unknown);
    let writer =
        Occupancy::census_unknown(target.clone(), "new worktree occupancy was not observed");
    Ok(WorktreeInfo {
        warnings,
        path: target.clone(),
        branch: Some(branch.as_str().to_owned()),
        head: entry_head,
        dirty,
        owner: Ok(None),
        primary: false,
        reused: false,
        occupancy: combine_occupancy(&target, Occupancy::Available, writer),
        lane: None,
        attempt: None,
        base: requested_base.map(|oid| oid.to_string()),
    })
}

/// Resolve the remote default for a new writer, with a local HEAD fallback warning.
pub fn default_creation_base(
    context: &WorktreeContext<'_>,
    facts: &RepoFacts,
    cancel: &CancelToken,
    remote: Option<&provenant_config::RemoteName>,
) -> Result<(GitOid, Vec<String>), WorktreeError> {
    if let Some(remote) = remote {
        match crate::utility::fetch_missing_remote_branch(
            context.executor,
            context.repo,
            context.utility,
            context.home,
            &format!("{remote}/HEAD"),
            context.mutation_budget,
            cancel,
        ) {
            Ok(crate::utility::RemoteBase::Found(oid)) => {
                let revision =
                    GitRevision::new(oid.to_string()).map_err(|_| WorktreeError::InvalidOutput)?;
                if let Ok(pinned) = facts.resolve_revision(context, revision, cancel) {
                    return Ok((pinned, Vec::new()));
                }
            }
            Err(crate::utility::UtilityError::Cancelled)
            | Err(crate::utility::UtilityError::Execution(
                provenant_os::exec::ExecError::Cancelled,
            )) => return Err(crate::utility::UtilityError::Cancelled.into()),
            _ => {}
        }
    }
    let head = GitRevision::new("HEAD").map_err(|_| WorktreeError::InvalidRequest)?;
    let oid = facts
        .resolve_revision(context, head, cancel)
        .map_err(|error| {
            if matches!(error, WorktreeError::NotFound) {
                WorktreeError::InvalidOutput
            } else {
                error
            }
        })?;
    let warning = default_base_warning(oid, remote);
    use provenant_records::warning::{DEFAULT_BASE_FALLBACK, Warning, warn};
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    warn(
        Warning::new(
            DEFAULT_BASE_FALLBACK,
            warning.clone(),
            provenant_records::warning::detected_source(DEFAULT_BASE_FALLBACK),
        )
        .subject(oid.to_string())
        .once_per_change(),
    );
    Ok((oid, vec![warning]))
}

fn default_base_warning(oid: GitOid, remote: Option<&provenant_config::RemoteName>) -> String {
    match remote {
        Some(remote) => {
            format!("could not fetch {remote}'s default branch; using local HEAD {oid}")
        }
        None => format!("this checkout has no remote; using local HEAD {oid}"),
    }
}

/// Report whether a failed `worktree add` left no observable artifacts.
///
/// The command can fail after another creator has populated the destination.
/// A prior absence check cannot identify who created files after the check, so
/// ambiguous destination, registration and branch artifacts are retained for
/// inspection instead of recursively deleting them.
pub(super) fn failed_add_artifacts_absent(
    context: &WorktreeContext<'_>,
    target: &Path,
    created_branch: Option<(&GitRefName, GitOid)>,
    cancel: &CancelToken,
) -> bool {
    let target_absent = match std::fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Ok(_) | Err(_) => false,
    };
    let admin_absent = match has_admin_entry_for_target(context.repo.common_git_dir(), target) {
        Some(present) => !present,
        None => false,
    };
    let branch_absent = match created_branch {
        None => true,
        Some((branch, _)) => read_branch_tips(context, cancel)
            .map(|tips| !tips.contains_key(branch))
            .unwrap_or(false),
    };
    target_absent && admin_absent && branch_absent
}

/// Return whether a worktree admin entry names `target`; unreadable state is
/// unknown so callers retain all artifacts.
fn has_admin_entry_for_target(common_git_dir: &Path, target: &Path) -> Option<bool> {
    let directory = common_git_dir.join("worktrees");
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    let entries = entries
        .take(MAX_WORKTREES + 1)
        .collect::<std::io::Result<Vec<_>>>()
        .ok()?;
    if entries.len() > MAX_WORKTREES {
        return None;
    }
    let wanted = target.join(".git");
    for entry in entries {
        let bytes = match std::fs::read(entry.path().join("gitdir")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if bytes.trim_ascii_end() == wanted.as_os_str().as_encoded_bytes() {
            return Some(true);
        }
    }
    Some(false)
}

/// The shared common-directory `HEAD` file and, when symbolic, the commit it
/// resolves to. This is the primary checkout's HEAD when one exists, and the
/// default branch for a bare repository. Read failures propagate: an unreadable
/// snapshot must not disable the check.
pub(super) fn common_head(
    context: &WorktreeContext<'_>,
    facts: &RepoFacts,
    cancel: &CancelToken,
) -> Result<(Vec<u8>, Option<GitOid>), WorktreeError> {
    let bytes = std::fs::read(context.repo.common_git_dir().join("HEAD"))
        .map_err(|_| WorktreeError::InvalidOutput)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| WorktreeError::InvalidOutput)?;
    let Some(name) = text.trim_end().strip_prefix("ref: ") else {
        return Ok((bytes, None));
    };
    let name = GitRefName::new(name).map_err(|_| WorktreeError::InvalidOutput)?;
    let commit = match facts.resolve_commit(context, name, cancel) {
        Ok(commit) => Some(commit),
        Err(WorktreeError::NotFound) => None,
        Err(error) => return Err(error),
    };
    Ok((bytes, commit))
}

/// Pin an admission base using the command's fact caps and remote provenance.
pub fn resolve_base(
    context: &WorktreeContext<'_>,
    revision: &str,
    cancel: &CancelToken,
) -> Result<GitOid, WorktreeError> {
    pin_revision(context, context.facts, revision, cancel)
}

pub(super) fn pin_revision(
    context: &WorktreeContext<'_>,
    facts: &RepoFacts,
    revision: &str,
    cancel: &CancelToken,
) -> Result<GitOid, WorktreeError> {
    GitRevision::new(revision).map_err(|_| WorktreeError::InvalidRequest)?;
    // A tracking ref can alias another ref on the host filesystem. Verify the
    // root against the remote's advertisement and apply any operators to that.
    let (root, suffix) = provenant_core::split_revision_root(revision);
    let parsed = GitRevision::new(root).map_err(|_| WorktreeError::InvalidRequest)?;
    let symbolic = facts.symbolic_revision(context, parsed, cancel)?;
    let symbolic_name = symbolic.as_deref().unwrap_or("");
    let tracking = symbolic_name.starts_with("refs/remotes/");
    let remote_head = (tracking && !root.contains('/') && GitRefName::branch(root).is_ok())
        .then(|| format!("{root}/HEAD"));
    // `remotes/origin/HEAD` and `refs/remotes/origin/HEAD` name the same
    // advertised default as `origin/HEAD`; symbolic resolution has already
    // followed them to a branch, so recover the remote from the spelling.
    let explicit_head = root
        .strip_prefix("refs/remotes/")
        .or_else(|| root.strip_prefix("remotes/"))
        .filter(|rest| rest.ends_with("/HEAD"));
    let candidate = if let Some(head) = &remote_head {
        head.as_str()
    } else if let Some(head) = explicit_head {
        head
    } else if root.ends_with("/HEAD") {
        root
    } else if tracking {
        symbolic_name
    } else {
        root
    };
    let remote = crate::utility::fetch_missing_remote_branch(
        context.executor,
        context.repo,
        context.utility,
        context.home,
        candidate,
        context.mutation_budget,
        cancel,
    )?;
    let verified_revision = match remote {
        crate::utility::RemoteBase::Found(oid) => format!("{oid}{suffix}"),
        crate::utility::RemoteBase::Missing => {
            return Err(WorktreeError::BaseNotFound {
                base: revision.to_owned(),
            });
        }
        // Git resolved the root to a remote-tracking ref, but the remote could
        // not vouch for it (for example `Origin/main` on a case-insensitive
        // filesystem, where the lookup finds `origin/main`). Falling back to the
        // local tracking OID would trust a ref the remote never advertised.
        crate::utility::RemoteBase::NotRemote if tracking => {
            return Err(WorktreeError::BaseUnverified {
                base: revision.to_owned(),
            });
        }
        crate::utility::RemoteBase::NotRemote => revision.to_owned(),
    };
    let parsed = GitRevision::new(&verified_revision).map_err(|_| WorktreeError::InvalidRequest)?;
    facts
        .resolve_revision(context, parsed, cancel)
        .map_err(|error| {
            if matches!(error, WorktreeError::NotFound) {
                WorktreeError::BaseNotFound {
                    base: revision.to_owned(),
                }
            } else {
                error
            }
        })
}

pub(super) fn execute_mutation(
    context: &WorktreeContext<'_>,
    mutation: GitMutation,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    // A failed or timed-out mutation may still have changed repository state.
    let _ = context.facts.take_inventory(context);
    context.workers.invalidate();
    if let GitMutation::DeleteRef {
        name,
        expected_old_oid,
    } = &mutation
        && name.as_str().starts_with("refs/heads/")
    {
        return match delete_ref_leased(context, name, *expected_old_oid, cancel)? {
            RefDeletion::Removed => Ok(()),
            RefDeletion::Absent => Err(WorktreeError::NotFound),
            RefDeletion::CheckedOut => Err(WorktreeError::CheckedOut),
            RefDeletion::Changed => Err(WorktreeError::MutationFailed {
                operation: GitMutationOperation::DeleteRef,
                lock_failure: false,
            }),
        };
    }
    let operation = match &mutation {
        GitMutation::BundleCreate { .. } => GitMutationOperation::BundleCreate,
        GitMutation::CreatePreservationRef { .. } => GitMutationOperation::PreserveRef,
        GitMutation::DiscardWorktree { .. } => GitMutationOperation::WorktreeRemove,
        GitMutation::FastForward { .. } => GitMutationOperation::FastForward,
        GitMutation::WorktreeAdd { .. } => GitMutationOperation::WorktreeAdd,
        GitMutation::WorktreeRemove { .. } => GitMutationOperation::WorktreeRemove,
        GitMutation::SetBranchConfig { .. } => GitMutationOperation::SetBranchConfig,
        GitMutation::DeleteRef { .. } => GitMutationOperation::DeleteRef,
    };
    let outcome = match execute_git_mutation(
        context.executor,
        context.repo,
        context.utility,
        mutation,
        context.mutation_budget,
        cancel,
    ) {
        Ok(outcome) => outcome,
        Err(UtilityError::GitLockTimedOut { .. }) => {
            // The bounded retry exhausted an observed Git lock collision. Keep
            // the typed mutation cause: callers branch on `mutation_failure()`
            // to tell a lock failure from other refusals, and the retry's named
            // timeout carries neither the operation nor the lock fact.
            return Err(WorktreeError::MutationFailed {
                operation,
                lock_failure: true,
            });
        }
        Err(error) => return Err(error.into()),
    };
    if exit_code(&outcome)? != 0 {
        // Classify bounded captured stderr, then discard it. Paths, config
        // values and credentials in Git's prose must never become error facts.
        let stderr = String::from_utf8_lossy(&outcome.stderr.bytes).to_ascii_lowercase();
        let lock_failure = stderr.contains("cannot lock")
            || stderr.contains("could not lock")
            || stderr.contains("unable to create") && stderr.contains(".lock")
            || stderr.contains("unable to lock");
        return Err(WorktreeError::MutationFailed {
            operation,
            lock_failure,
        });
    }
    Ok(())
}

pub(super) const MAX_PRUNE_BRANCHES: usize = 100;

pub(super) struct RemovedTree {
    archive: Option<ArchiveInfo>,
    pub(super) info: WorktreeInfo,
    pub(super) lane_cache: Option<PathBuf>,
    pub(super) _writer: LockGuard,
}

/// The registration still names this tree with its branch and head, unheld.
pub(super) fn tree_unchanged(
    fresh: &[GitWorktree],
    entry: &GitWorktree,
    head: GitOid,
) -> Result<(), WorktreeError> {
    let canonical = canonicalize(&entry.path)?;
    let current = fresh
        .iter()
        .find(|tree| canonicalize(&tree.path).ok().as_deref() == Some(&canonical))
        .ok_or(WorktreeError::IdentityChanged)?;
    if current.branch != entry.branch
        || current.head != Some(head)
        || current.locked
        || current.prunable
    {
        return Err(WorktreeError::IdentityChanged);
    }
    Ok(())
}

pub(super) fn matching_worktree<'a>(
    entries: &'a [GitWorktree],
    branch: &GitRefName,
    primary_root: Option<&Path>,
) -> Result<Option<&'a GitWorktree>, WorktreeError> {
    let primary_root = primary_root.map(canonicalize).transpose()?;
    let mut found = None;
    for entry in entries
        .iter()
        .filter(|entry| !entry.prunable && entry.branch.as_ref() == Some(branch))
    {
        let path = canonicalize(&entry.path)?;
        if primary_root.as_ref() == Some(&path) {
            return Err(WorktreeError::Primary);
        }
        if found.is_some() {
            return Err(WorktreeError::InvalidOutput);
        }
        found = Some(entry);
    }
    Ok(found)
}

pub(super) fn checked_out_elsewhere(
    entries: &[GitWorktree],
    branch: &GitRefName,
    allowed_path: Option<&Path>,
) -> Result<bool, WorktreeError> {
    let allowed = allowed_path.map(canonicalize).transpose()?;
    for entry in entries
        .iter()
        .filter(|entry| !entry.prunable && entry.branch.as_ref() == Some(branch))
    {
        if allowed.is_none() {
            return Ok(true);
        }
        let path = canonicalize(&entry.path)?;
        if allowed.as_ref() != Some(&path) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ensure the candidate tip survives beyond its checkout. The current branch
/// is excluded because retirement may delete it after removing the worktree.
fn preserve_unsubsumed_tip(
    context: &WorktreeContext<'_>,
    entry: &GitWorktree,
    tip: GitOid,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    let references = retained_refs(context, entry.branch.as_ref(), None, &[], cancel)?;
    for reference in references {
        if is_ancestor(context, tip, reference.commit, cancel)? {
            return Ok(());
        }
    }
    super::refs::preserve_tip(context, tip, cancel)?;
    Ok(())
}

/// The same fenced removal core with one durable-authority callback after the
/// final worktree checks and immediately before Git mutation.
#[allow(clippy::too_many_arguments)]
pub(super) fn remove_tree_when_before_delete(
    context: &WorktreeContext<'_>,
    entry: &GitWorktree,
    expected_head: GitOid,
    cancel: &CancelToken,
    eligible: &dyn Fn(bool) -> Result<(), WorktreeError>,
    output: Option<&provenant_config::ProjectGcSettings>,
    discard: bool,
    before_delete: impl FnOnce(
        &VerifiedWorktree,
        &Path,
        Option<&ArchiveInfo>,
    ) -> Result<(), WorktreeError>,
) -> Result<RemovedTree, WorktreeError> {
    if entry.locked || entry.prunable {
        return Err(WorktreeError::GitEntryHeld {
            locked: entry.locked,
        });
    }
    let canonical = canonicalize(&entry.path)?;
    if context
        .layout
        .project()
        .map(canonicalize)
        .transpose()?
        .as_ref()
        == Some(&canonical)
    {
        return Err(WorktreeError::Primary);
    }
    let locked = lock_worktree_for_mutation(context, entry, cancel)?;
    remove_tree_when_before_delete_locked(
        context,
        entry,
        expected_head,
        locked,
        cancel,
        eligible,
        output,
        discard,
        None,
        before_delete,
    )
}

/// Hook run under the writer lease before removal walks declared output.
type BeforeOutput<'a> = &'a mut dyn FnMut(&VerifiedWorktree) -> Result<(), WorktreeError>;

/// Continue the same fenced removal while the caller retains its verified
/// writer lease. Landing uses `before_output` to prune declared output only
/// after removal eligibility is established, then rechecks eligibility before
/// the shared removal core can mutate Git state.
#[allow(clippy::too_many_arguments)]
pub(super) fn remove_tree_when_before_delete_locked(
    context: &WorktreeContext<'_>,
    entry: &GitWorktree,
    expected_head: GitOid,
    mut locked: LockedWorktree,
    cancel: &CancelToken,
    eligible: &dyn Fn(bool) -> Result<(), WorktreeError>,
    output: Option<&provenant_config::ProjectGcSettings>,
    discard: bool,
    before_output: Option<BeforeOutput<'_>>,
    before_delete: impl FnOnce(
        &VerifiedWorktree,
        &Path,
        Option<&ArchiveInfo>,
    ) -> Result<(), WorktreeError>,
) -> Result<RemovedTree, WorktreeError> {
    if entry.locked || entry.prunable {
        return Err(WorktreeError::GitEntryHeld {
            locked: entry.locked,
        });
    }
    let canonical = canonicalize(&entry.path)?;
    if context
        .layout
        .project()
        .map(canonicalize)
        .transpose()?
        .as_ref()
        == Some(&canonical)
    {
        return Err(WorktreeError::Primary);
    }
    context.repo.revalidate()?;
    tree_unchanged(
        &context.facts.fresh_inventory(context, cancel)?,
        entry,
        expected_head,
    )?;
    eligible(true)?;
    if let Some(before_output) = before_output {
        before_output(&locked.verified)?;
        // Output walking can take long enough for eligibility evidence to
        // change. Keep the same writer lease and revalidate before removal.
        eligible(true)?;
    }
    let prepared =
        worktree_dirty_at(context, locked.verified.repo(), cancel)? == WorktreeCondition::Ignored;
    if prepared && !discard {
        let settings = output.cloned().unwrap_or_default();
        gc::prepare_removal(
            context,
            locked.verified.repo(),
            &settings.regenerable,
            &settings.keep,
            cancel,
        )?;
        refresh_census_under_custody(context, &canonical)?;
    }
    // Output preparation can take time. Recheck registration, head and lane
    // eligibility before removing the tree while exclusive worktree custody is held.
    if prepared {
        eligible(true)?;
    }
    context.repo.revalidate()?;
    tree_unchanged(
        &context.facts.fresh_inventory(context, cancel)?,
        entry,
        expected_head,
    )?;
    eligible(true)?;
    let submodules = verify_removal_submodules(context, locked.verified.repo(), cancel)?;
    let cleanliness =
        worktree_cleanliness_with_attempt_indexes_at(context, locked.verified.repo(), cancel)?;
    removal_verdict(&cleanliness, discard, false)?;
    // Explicit discard always has a durable archive before its retirement intent
    // and Git mutation; the archive id and exact tip become the S2 proof.
    let archive = if discard {
        let captured = archive::capture(context, locked.verified.repo(), expected_head, cancel)?;
        tree_unchanged(
            &context.facts.fresh_inventory(context, cancel)?,
            entry,
            expected_head,
        )?;
        Some(captured)
    } else {
        None
    };
    // A discard archive carries its own durable bundle and proof. Every other
    // removal must first have a surviving ref or a recorded preservation ref.
    if archive.is_none() {
        preserve_unsubsumed_tip(context, entry, expected_head, cancel)?;
        tree_unchanged(
            &context.facts.fresh_inventory(context, cancel)?,
            entry,
            expected_head,
        )?;
    }
    // Only destruction refuses: removing a worktree whose lease is live with
    // another lane is an `other_work` boundary. A lapsed lease never triggers
    // this guard; its uncommitted files are retained by the caller's archive.
    if let Some((holder, live)) = live_writer_holder(context, &canonical) {
        let subject = CustodySubject {
            kind: SubjectKind::Worktree,
            id: canonical.to_string_lossy().into_owned(),
        };
        guard_destructive_worktree("worktree remove", &subject, live, holder)?;
    }
    before_delete(&locked.verified, &canonical, archive.as_ref())?;
    // A cache that cannot be derived must not block removal; warn and skip it.
    let cargo_cache = crate::permissions::worktree_cargo_cache_path(context.home, &locked.verified)
        .map_err(|error| warn_cache_removal(&error))
        .ok();
    let verified_path = locked.verified.path().to_path_buf();
    execute_mutation(
        context,
        if discard || !submodules.is_empty() {
            GitMutation::DiscardWorktree {
                path: verified_path,
            }
        } else {
            GitMutation::WorktreeRemove {
                path: verified_path,
            }
        },
        cancel,
    )?;
    context.repo.revalidate()?;
    // Keep writer exclusion through cache detachment and verified deletion.
    // Cleanup remains best-effort after Git has removed the worktree.
    let info = WorktreeInfo {
        warnings: Vec::new(),
        path: canonical,
        branch: entry
            .branch
            .as_ref()
            .map(|branch| branch.as_str().to_owned()),
        head: expected_head,
        dirty: WorktreeCondition::Clean,
        owner: Err("worktree registration was not observed".into()),
        primary: false,
        reused: false,
        occupancy: Occupancy::Available,
        lane: None,
        attempt: None,
        base: None,
    };
    let writer = locked.writer.take().ok_or(WorktreeError::UnknownWriter)?;
    Ok(RemovedTree {
        archive,
        info,
        lane_cache: cargo_cache,
        _writer: writer,
    })
}

/// Output preparation can take long enough for a native process to enter the
/// tree. Refresh under the retained writer lease before a held-repository
/// removal; land requires complete Free, ordinary custody rejects only a
/// positive occupant as before.
pub(super) fn refresh_census_under_custody(
    context: &WorktreeContext<'_>,
    root: &Path,
) -> Result<(), WorktreeError> {
    context.workers.invalidate();
    let (states, details) = context
        .workers
        .observe_roots_with_details(std::slice::from_ref(&root.to_path_buf()));
    match states.get(root) {
        Some(Occupancy::Available) => Ok(()),
        Some(Occupancy::Unknown { .. }) if !context.workers.requires_complete_census() => Ok(()),
        Some(Occupancy::Unknown { evidence, .. }) => Err(WorktreeError::IncompleteCensus {
            detail: details
                .get(root)
                .cloned()
                .unwrap_or_else(|| evidence.clone()),
        }),
        Some(Occupancy::Observed { .. }) => Err(live_refusal(context.workers, root)),
        Some(Occupancy::Held) => Err(WorktreeError::LockBusy),
        None if !context.workers.requires_complete_census() => Ok(()),
        None => Err(WorktreeError::IncompleteCensus {
            detail: context.workers.incomplete_census_detail(),
        }),
    }
}

pub(super) fn warn_cache_removal(error: &crate::permissions::PermissionError) {
    use provenant_records::warning::{CACHE_REMOVAL_FAILED, Warning, warn};
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    warn(Warning::new(
        CACHE_REMOVAL_FAILED,
        format!("could not remove worktree lane cache: {error}"),
        provenant_records::warning::detected_source(CACHE_REMOVAL_FAILED),
    ));
}

/// Pins an integration ref given by name. A local branch wins, then a
/// remote-tracking ref such as `origin/main`, so a stale local branch does not
/// hide a merge that landed on the remote.
pub(super) fn pin_integration(
    context: &WorktreeContext<'_>,
    text: &str,
    cancel: &CancelToken,
) -> Result<(GitRefName, GitOid), WorktreeError> {
    let facts = context.facts;
    let candidates = [
        GitRefName::new(text),
        GitRefName::branch(text),
        GitRefName::remote_tracking(text),
    ];
    let mut invalid = true;
    for candidate in candidates.into_iter().flatten() {
        invalid = false;
        match facts.resolve_commit(context, candidate.clone(), cancel) {
            Ok(oid) => {
                let oid = if candidate.as_str().starts_with("refs/remotes/") {
                    pin_revision(context, facts, candidate.as_str(), cancel)?
                } else {
                    oid
                };
                return Ok((candidate, oid));
            }
            Err(WorktreeError::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Err(if invalid {
        WorktreeError::InvalidRequest
    } else {
        WorktreeError::NotFound
    })
}

/// The worktree a name refers to: its branch, or its directory name under
/// the configured worktree layout. Two different worktrees matching one name are ambiguous.
pub(super) fn named_worktree<'a>(
    entries: &'a [GitWorktree],
    name: &str,
    primary_root: Option<&Path>,
) -> Result<&'a GitWorktree, WorktreeError> {
    let branch = GitRefName::branch(name).ok();
    let primary_root = primary_root.map(canonicalize).transpose()?;
    let mut found: Option<&GitWorktree> = None;
    for (path, entry) in canonical_worktree_paths(entries)? {
        let by_branch = branch
            .as_ref()
            .is_some_and(|branch| entry.branch.as_ref() == Some(branch));
        let by_directory = path.file_name() == Some(OsStr::new(name));
        if !by_branch && !by_directory {
            continue;
        }
        if primary_root.as_ref() == Some(&path) {
            return Err(WorktreeError::Primary);
        }
        match found {
            Some(first) if !std::ptr::eq(first, entry) => {
                return Err(WorktreeError::AmbiguousName { name: name.into() });
            }
            _ => found = Some(entry),
        }
    }
    if let Some(entry) = found {
        return Ok(entry);
    }
    if entries.iter().any(|entry| {
        entry.prunable
            && (branch
                .as_ref()
                .is_some_and(|branch| entry.branch.as_ref() == Some(branch))
                || entry.path.file_name() == Some(OsStr::new(name)))
    }) {
        return Err(WorktreeError::StaleRegistration);
    }
    Err(WorktreeError::NotFound)
}

pub(super) fn pin_branch_ref(
    context: &WorktreeContext<'_>,
    reference: &str,
    cancel: &CancelToken,
) -> Result<(GitRefName, GitOid), WorktreeError> {
    let reference = GitRefName::new(reference)
        .or_else(|_| GitRefName::branch(reference))
        .map_err(|_| WorktreeError::InvalidRequest)?;
    let oid = context
        .facts
        .resolve_commit(context, reference.clone(), cancel)?;
    Ok((reference, oid))
}

/// The one removal cleanliness verdict, shared by applied removal and GC
/// preview so a preview never promises a removal that applying refuses. A
/// preview accepts ignored paths because `precheck_removal` separately proves
/// they are all outputs its plan removes first.
pub(super) fn removal_verdict(
    cleanliness: &WorktreeCleanliness,
    discard: bool,
    preview: bool,
) -> Result<(), WorktreeError> {
    match cleanliness {
        WorktreeCleanliness::Clean => Ok(()),
        WorktreeCleanliness::Dirty(..) | WorktreeCleanliness::Ignored if discard => Ok(()),
        WorktreeCleanliness::Ignored if preview => Ok(()),
        WorktreeCleanliness::Dirty(paths, _) => Err(WorktreeError::Dirty(paths.clone())),
        WorktreeCleanliness::Ignored => Err(WorktreeError::Dirty(String::new())),
        WorktreeCleanliness::GitOperationInProgress => Err(WorktreeError::GitOperationInProgress),
        WorktreeCleanliness::Unknown => Err(WorktreeError::UnknownWriter),
    }
}

pub(super) fn retain_reason(error: &WorktreeError) -> RetainReason {
    if error.admission_cause() == Some(AdmissionCause::RegistryLockTimeout) {
        return RetainReason::LockBusy;
    }
    match error {
        WorktreeError::Dirty(_) | WorktreeError::IgnoredPaths(_) => RetainReason::Dirty,
        WorktreeError::GitOperationInProgress => RetainReason::GitOperationInProgress,
        WorktreeError::LiveWriter | WorktreeError::LiveProcess(_) => RetainReason::LiveWriter,
        WorktreeError::LockBusy => RetainReason::LockBusy,
        WorktreeError::Cancelled | WorktreeError::IncompleteCensus { .. } => {
            RetainReason::UnknownWriter
        }
        error if error.is_custody_unknown() => RetainReason::UnknownWriter,
        WorktreeError::CheckedOut => RetainReason::CheckedOut,
        WorktreeError::IdentityChanged => RetainReason::Changed,
        WorktreeError::UnprovenLanding { .. } => RetainReason::NotMerged,
        WorktreeError::Primary => RetainReason::Primary,
        WorktreeError::NotFound => RetainReason::Unregistered,
        _ => RetainReason::GitFailure,
    }
}

pub(super) fn retain(outcome: &mut RemoveOutcome, branch: &GitRefName, reason: RetainReason) {
    outcome.retained.push(RetainedBranch {
        branch: branch.short_name().to_owned(),
        reason,
        detail: None,
    });
}

#[derive(Clone, Copy)]
pub(super) struct PruneRange<'a> {
    pub(super) integration: &'a GitRefName,
    pub(super) tip: GitOid,
}

/// Which removal asked for the branch, which decides how contained branches
/// are treated.
#[derive(Clone, Copy, Debug)]
pub(super) enum Policy {
    Sweep,
    Named { discard: bool },
}

/// What becomes of a candidate branch. Decided before any worktree is touched,
/// so an unmerged worktree is never removed by a merged sweep.
#[derive(Clone, Copy, Debug)]
pub(super) enum Disposition {
    Keep(RetainReason),
    Merged,
    Discard,
}

pub(super) fn keep_disposition(
    context: &WorktreeContext<'_>,
    branch: &GitRefName,
    tip: GitOid,
    range: PruneRange<'_>,
    policy: Policy,
    cancel: &CancelToken,
) -> Disposition {
    let PruneRange {
        integration,
        tip: integration_tip,
    } = range;
    if branch == integration {
        return Disposition::Keep(RetainReason::IntegrationRef);
    }
    // A named removal deletes a branch whose commits are all contained in the
    // integration branch. A sweep keeps those, since a fresh lane branch at
    // the tip may be about to get work.
    if tip == integration_tip {
        return match policy {
            Policy::Sweep => Disposition::Keep(RetainReason::AtIntegrationTip),
            Policy::Named { .. } => Disposition::Merged,
        };
    }
    let target = LandingTarget {
        reference: Some(integration.clone()),
        tip: integration_tip,
    };
    match landed::landed_on(context, tip, &target, cancel) {
        Ok(true) => {}
        Ok(false) => {
            return match policy {
                Policy::Named { discard: true } => Disposition::Discard,
                _ => Disposition::Keep(RetainReason::NotMerged),
            };
        }
        Err(error) => return Disposition::Keep(retain_reason(&error)),
    }
    if let Policy::Named { .. } = policy {
        return Disposition::Merged;
    }
    match is_first_parent_commit(context, integration_tip, tip, cancel) {
        Ok(false) => Disposition::Merged,
        Ok(true) => Disposition::Keep(RetainReason::NoUniqueCommit),
        Err(error) => Disposition::Keep(retain_reason(&error)),
    }
}

/// Delete the local ref once its worktree is gone, under the exact expected
/// tip, after rechecking that no other worktree has it checked out.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_branch(
    context: &WorktreeContext<'_>,
    branch: &GitRefName,
    tip: GitOid,
    disposition: Disposition,
    landing: Option<&provenant_records::custody::LandedEvidence>,
    forge: Option<&dyn Fn() -> ForgeObservation>,
    cancel: &CancelToken,
    outcome: &mut RemoveOutcome,
) -> Result<Option<provenant_records::custody::LandedEvidence>, WorktreeError> {
    let (discard, completion) = match disposition {
        Disposition::Keep(reason) => {
            retain(outcome, branch, reason);
            return Ok(None);
        }
        Disposition::Merged => {
            let evidence = landing.ok_or(WorktreeError::RegistrationUnconfirmed)?;
            if evidence.predicate != provenant_records::custody::LandingPredicate::Landed {
                return Err(WorktreeError::InvalidRequest);
            }
            revalidate_landing_evidence_with_forge(context, tip, evidence, forge, cancel)?;
            (false, Some(evidence.clone()))
        }
        Disposition::Discard => (true, None),
    };
    context.repo.revalidate()?;
    let fresh = context.facts.fresh_inventory(context, cancel)?;
    if checked_out_elsewhere(&fresh, branch, None)? {
        retain(outcome, branch, RetainReason::CheckedOut);
        return Ok(None);
    }
    match context
        .facts
        .resolve_commit(context, branch.clone(), cancel)
    {
        Ok(current) if current == tip => {}
        Ok(_) => {
            retain(outcome, branch, RetainReason::Changed);
            return Ok(None);
        }
        Err(WorktreeError::NotFound) => {
            retain(outcome, branch, RetainReason::RefAbsent);
            return Ok(None);
        }
        Err(error) => {
            retain(outcome, branch, retain_reason(&error));
            return Ok(None);
        }
    }
    context.repo.revalidate()?;
    if let Some(evidence) = &completion {
        revalidate_landing_evidence_with_forge(context, tip, evidence, forge, cancel)?;
    }
    let _ = context.facts.take_inventory(context);
    let deleted = execute_mutation(
        context,
        GitMutation::DeleteRef {
            name: branch.clone(),
            expected_old_oid: tip,
        },
        cancel,
    );
    match deleted {
        Ok(()) => {
            let short = branch.short_name().to_owned();
            if discard {
                outcome.discarded.push(DiscardedRef {
                    branch: short,
                    head: tip,
                });
            } else {
                outcome.pruned_refs.push(short);
            }
            Ok(completion)
        }
        Err(WorktreeError::NotFound) => {
            retain(outcome, branch, RetainReason::RefAbsent);
            Ok(None)
        }
        Err(WorktreeError::CheckedOut) => {
            retain(outcome, branch, RetainReason::CheckedOut);
            Ok(None)
        }
        Err(error) => {
            retain(outcome, branch, retain_reason(&error));
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn remove_merged_candidate(
    context: &WorktreeContext<'_>,
    branch: &GitRefName,
    range: PruneRange<'_>,
    entries: &[GitWorktree],
    branch_tips: &BTreeMap<GitRefName, GitOid>,
    cancel: &CancelToken,
    outcome: &mut RemoveOutcome,
    detached: &mut Vec<RemovedTree>,
    output: &provenant_config::ProjectGcSettings,
    retirement: Option<(&dyn RetirementPort, provenant_core::ActorId)>,
) -> Result<(), WorktreeError> {
    let Some(tip) = branch_tips.get(branch).copied() else {
        retain(outcome, branch, RetainReason::Changed);
        return Ok(());
    };
    let disposition = keep_disposition(context, branch, tip, range, Policy::Sweep, cancel);
    if let Disposition::Keep(reason) = disposition {
        retain(outcome, branch, reason);
        return Ok(());
    }
    let entry = match matching_worktree(entries, branch, context.layout.project()) {
        Ok(entry) => entry,
        Err(error) => {
            retain(outcome, branch, retain_reason(&error));
            return Ok(());
        }
    };
    let evidence = provenant_records::custody::LandedEvidence {
        predicate: provenant_records::custody::LandingPredicate::Landed,
        source: provenant_records::custody::LandingSource::IntegrationTarget {
            reference: range.integration.as_str().to_owned(),
            commit: range.tip,
        },
    };
    let completion = provenant_records::custody::RemovalEvidence::Landing {
        evidence: evidence.clone(),
    };
    let decision =
        retirement.map(
            |(_, authority)| provenant_records::custody::RetirementDecision::Discard {
                authority,
                evidence: provenant_records::custody::RemovalEvidence::Landing {
                    evidence: evidence.clone(),
                },
            },
        );
    // A removed worktree remains protected by its retained writer lease while
    // the branch is settled. Ref-only deletion uses Git's expected-tip lock.
    let mut record = None;
    let mut held = match entry {
        None => {
            if let (Some((port, _)), Some(decision)) = (retirement, decision.clone()) {
                record = Some(super::gc::begin_reference_retirement(
                    context, port, branch, tip, decision, cancel,
                )?);
            }
            None
        }
        Some(entry) => {
            if entry.head != Some(tip) {
                retain(outcome, branch, RetainReason::Changed);
                return Ok(());
            }
            if entry.locked || entry.prunable {
                retain(outcome, branch, RetainReason::LockedOrPrunable);
                return Ok(());
            }
            let canonical = canonicalize(&entry.path)?;
            let eligible = |_census: bool| {
                let refs = retained_refs(context, Some(branch), None, &[], cancel)?;
                if matches!(
                    removal_evidence(context, tip, &refs, cancel)?,
                    LandingAssessment::Proven(_)
                ) {
                    Ok(())
                } else {
                    Err(WorktreeError::IdentityChanged)
                }
            };
            let mut record_started = None;
            let removed = remove_tree_when_before_delete(
                context,
                entry,
                tip,
                cancel,
                &eligible,
                Some(output),
                false,
                |verified, path, _archive| {
                    if path != canonical {
                        return Err(WorktreeError::IdentityChanged);
                    }
                    revalidate_landing_evidence(context, tip, &evidence, cancel)?;
                    if let (Some((port, _)), Some(decision)) = (retirement, decision.clone()) {
                        let owner = load_owner(verified)?;
                        let lane = WorktreeInfo {
                            warnings: Vec::new(),
                            path: path.to_path_buf(),
                            branch: Some(branch.as_str().to_owned()),
                            head: tip,
                            dirty: WorktreeCondition::Clean,
                            owner: Ok(owner.clone()),
                            primary: false,
                            reused: false,
                            occupancy: Occupancy::Available,
                            lane: None,
                            attempt: None,
                            base: None,
                        }
                        .with_owner_identity();
                        record_started = Some(super::gc::begin_worktree_retirement(
                            context, port, &lane, verified, decision, cancel,
                        )?);
                    }
                    Ok(())
                },
            );
            let mut removed = match removed {
                Ok(removed) => removed,
                Err(error) => {
                    if let (Some((port, _)), Some(record)) = (retirement, record_started.as_ref()) {
                        super::gc::fail_worktree_retirement(
                            port,
                            record,
                            &canonical,
                            error.to_string(),
                        )?;
                    }
                    retain(outcome, branch, retain_reason(&error));
                    return Ok(());
                }
            };
            if let Some(archive) = removed.archive.take() {
                outcome.archives.push(archive);
            }
            outcome.removed.push(removed.info.clone());
            if let (Some((port, _)), Some(record_started)) = (retirement, record_started.as_ref()) {
                match super::gc::finish_worktree_retirement(
                    port,
                    record_started,
                    &removed.info.path,
                    completion.clone(),
                ) {
                    Ok(finished) => record = Some(finished),
                    Err(error) => {
                        detached.push(removed);
                        return Err(error);
                    }
                }
            } else if retirement.is_some() {
                detached.push(removed);
                return Err(WorktreeError::RegistrationUnconfirmed);
            }
            Some(removed)
        }
    };
    let result = settle_branch(
        context,
        branch,
        tip,
        disposition,
        Some(&evidence),
        None,
        cancel,
        outcome,
    );
    let completion = result
        .as_ref()
        .ok()
        .and_then(|evidence| evidence.as_ref())
        .map(
            |evidence| provenant_records::custody::RemovalEvidence::Landing {
                evidence: evidence.clone(),
            },
        )
        .unwrap_or(completion);
    let reference_removed = outcome
        .pruned_refs
        .iter()
        .any(|name| name == branch.short_name())
        || outcome
            .discarded
            .iter()
            .any(|discarded| discarded.branch == branch.short_name());
    let reference_update = match (retirement, record.as_ref()) {
        (Some((port, _)), Some(record)) => Some(super::gc::finish_reference_retirement(
            port,
            record,
            reference_removed,
            completion,
        )),
        (Some(_), None) => Some(Err(WorktreeError::RegistrationUnconfirmed)),
        (None, _) => None,
    };
    if let Some(removed) = held.take() {
        detached.push(removed);
    }
    result?;
    if let Some(update) = reference_update {
        update?;
    }
    Ok(())
}

/// The common repository's integration branch, pinned to its tip. A detached
/// common HEAD names no integration branch, so removal by name refuses.
pub(super) fn common_integration(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<(GitRefName, GitOid), WorktreeError> {
    let bytes = std::fs::read(context.repo.common_git_dir().join("HEAD"))
        .map_err(|_| WorktreeError::InvalidOutput)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| WorktreeError::InvalidOutput)?;
    let name = text
        .trim_end()
        .strip_prefix("ref: ")
        .ok_or(WorktreeError::DetachedPrimary)?;
    pin_branch_ref(context, name, cancel)
}

/// Read-only dirty/output prechecks before a caller releases recovered writer
/// custody. The caller holds the writer lock; removal rechecks after recovery.
pub fn check_removal_preconditions(
    context: &WorktreeContext<'_>,
    worktree: &VerifiedWorktree,
    output: &provenant_config::ProjectGcSettings,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    worktree.repo().revalidate()?;
    match worktree_cleanliness_with_attempt_indexes_at(context, worktree.repo(), cancel)? {
        WorktreeCleanliness::Clean => Ok(()),
        WorktreeCleanliness::Ignored => gc::precheck_removal(
            context,
            worktree.repo(),
            &output.regenerable,
            &output.keep,
            cancel,
        ),
        WorktreeCleanliness::Dirty(paths, _) => Err(WorktreeError::Dirty(paths)),
        WorktreeCleanliness::GitOperationInProgress => Err(WorktreeError::GitOperationInProgress),
        WorktreeCleanliness::Unknown => Err(WorktreeError::UnknownWriter),
    }
}

fn retirement_decision_for_removal(
    authority: provenant_core::ActorId,
    remove_reference: bool,
    landing: Option<provenant_records::custody::LandedEvidence>,
    archive: Option<&ArchiveInfo>,
    expected_tip: GitOid,
) -> Result<provenant_records::custody::RetirementDecision, WorktreeError> {
    use provenant_records::custody::{ArchiveProof, RemovalEvidence, RetirementDecision};
    let evidence = if let Some(archive) = archive {
        let proof = ArchiveProof {
            id: archive.id.clone(),
            tip: archive.tip,
        };
        if !proof.valid_for(expected_tip) {
            return Err(WorktreeError::IdentityChanged);
        }
        RemovalEvidence::ExplicitDiscard {
            archive: Some(proof),
        }
    } else if let Some(evidence) = landing {
        RemovalEvidence::Landing { evidence }
    } else {
        return Err(WorktreeError::RegistrationUnconfirmed);
    };
    Ok(if remove_reference {
        RetirementDecision::Discard {
            authority,
            evidence,
        }
    } else {
        RetirementDecision::RetireWorktree {
            authority,
            evidence,
        }
    })
}

fn revalidate_landing_evidence(
    context: &WorktreeContext<'_>,
    tip: GitOid,
    evidence: &provenant_records::custody::LandedEvidence,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    use provenant_records::custody::LandingSource;

    let target = match &evidence.source {
        LandingSource::RetainedRef { commit, .. }
        | LandingSource::IntegrationTarget { commit, .. } => *commit,
        LandingSource::TreeEquivalent { target, .. } => *target,
        LandingSource::ForgeMerged {
            merge_commit: Some(commit),
            ..
        } => *commit,
        LandingSource::ForgeMerged {
            merge_commit: None, ..
        } => return Err(WorktreeError::IdentityChanged),
    };
    if super::gc::verify_retirement_landing_evidence(context, tip, target, evidence, cancel)? {
        Ok(())
    } else {
        Err(WorktreeError::IdentityChanged)
    }
}

/// At named-removal apply, a missing or invalidated proof is a landing
/// refusal. Repository binding errors remain separately typed by the utility.
pub(super) fn revalidate_named_landing_evidence(
    context: &WorktreeContext<'_>,
    branch: Option<&GitRefName>,
    tip: GitOid,
    evidence: &provenant_records::custody::LandedEvidence,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    revalidate_landing_evidence(context, tip, evidence, cancel).map_err(|error| match error {
        WorktreeError::IdentityChanged | WorktreeError::NotFound => {
            WorktreeError::UnprovenLanding {
                branch: branch
                    .map(|branch| branch.as_str().to_owned())
                    .unwrap_or_else(|| "detached HEAD".into()),
            }
        }
        other => other,
    })
}

fn revalidate_landing_evidence_with_forge(
    context: &WorktreeContext<'_>,
    tip: GitOid,
    evidence: &provenant_records::custody::LandedEvidence,
    forge: Option<&dyn Fn() -> ForgeObservation>,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    use provenant_records::custody::LandingSource;

    if let LandingSource::ForgeMerged {
        pr,
        head,
        merge_commit: None,
    } = &evidence.source
    {
        return match forge.map(|read| read()) {
            Some(ForgeObservation::Merged {
                pr: current_pr,
                head: current_head,
                ..
            }) if current_pr == *pr && current_head == *head && *head == tip => Ok(()),
            _ => Err(WorktreeError::IdentityChanged),
        };
    }

    revalidate_landing_evidence(context, tip, evidence, cancel)
}

/// Remove one named worktree or prune a caller-scoped set of merged refs.
/// Durable retirement intent is written before any worktree or ref mutation.
pub fn remove_with_retirement(
    context: &WorktreeContext<'_>,
    request: WorktreeRemove,
    cancel: &CancelToken,
    output: &provenant_config::ProjectGcSettings,
    port: &dyn RetirementPort,
    authority: provenant_core::ActorId,
) -> Result<RemoveOutcome, WorktreeError> {
    remove_with_owner(
        context,
        request,
        cancel,
        output,
        None,
        Some((port, authority)),
    )
}

/// Remove a freshly created lane only while it is still owned by this operation.
/// The owner is checked again under writer custody.
#[cfg(test)]
pub fn remove_created_by_operation(
    context: &WorktreeContext<'_>,
    name: String,
    expected_head: GitOid,
    operation: &provenant_core::OperationId,
    cancel: &CancelToken,
) -> Result<RemoveOutcome, WorktreeError> {
    remove_with_owner(
        context,
        WorktreeRemove::Name {
            name,
            discard: false,
            integration: None,
            expected_head: Some(expected_head),
        },
        cancel,
        &Default::default(),
        Some(operation),
        None,
    )
}

fn remove_with_owner(
    context: &WorktreeContext<'_>,
    request: WorktreeRemove,
    cancel: &CancelToken,
    output: &provenant_config::ProjectGcSettings,
    operation: Option<&provenant_core::OperationId>,
    retirement: Option<(&dyn RetirementPort, provenant_core::ActorId)>,
) -> Result<RemoveOutcome, WorktreeError> {
    validate_binding(context)?;
    let mut detached = Vec::new();
    let result = (|| {
        context.repo.revalidate()?;
        let entries = context.facts.fresh_inventory(context, cancel)?;
        let mut outcome = RemoveOutcome::default();
        match request {
            WorktreeRemove::Name {
                name,
                discard,
                integration,
                expected_head,
            } => {
                if discard && retirement.is_none() {
                    return Err(WorktreeError::RegistrationUnconfirmed);
                }
                let (integration, integration_tip) = match integration {
                    Some(text) => pin_integration(context, &text, cancel)?,
                    None => common_integration(context, cancel)?,
                };
                let branch_tips = read_branch_tips(context, cancel)?;
                let entry = named_worktree(&entries, &name, context.layout.project())?;
                let tip = entry.head.ok_or(WorktreeError::InvalidOutput)?;

                let remove_named = |retirement_plan: Option<(
                    bool,
                    Option<provenant_records::custody::LandedEvidence>,
                )>| {
                    let eligible = |_census: bool| {
                        if !discard {
                            let refs =
                                retained_refs(context, entry.branch.as_ref(), None, &[], cancel)?;
                            if !matches!(
                                removal_evidence(context, tip, &refs, cancel)?,
                                LandingAssessment::Proven(_)
                            ) {
                                return Err(WorktreeError::UnprovenLanding {
                                    branch: entry
                                        .branch
                                        .as_ref()
                                        .map(|branch| branch.as_str().to_owned())
                                        .unwrap_or_else(|| "detached HEAD".into()),
                                });
                            }
                        }
                        if let Some(operation) = operation {
                            let tree = verify_worktree(context.repo, &entry.path)?;
                            let owner = load_owner(&tree)?.ok_or(WorktreeError::UnknownWriter)?;
                            if owner.origin != WorktreeOrigin::Lane
                                || owner.operation_id.as_ref() != Some(operation)
                            {
                                return Err(WorktreeError::IdentityChanged);
                            }
                        }
                        Ok(())
                    };
                    let canonical = canonicalize(&entry.path)?;
                    let mut retirement_record = None;
                    let mut retirement_completion = None;
                    let result = remove_tree_when_before_delete(
                        context,
                        entry,
                        tip,
                        cancel,
                        &eligible,
                        Some(output),
                        discard,
                        |verified, path, archive| {
                            if let Some((port, authority)) = retirement {
                                if path != canonical {
                                    return Err(WorktreeError::IdentityChanged);
                                }
                                let (remove_reference, landing) = retirement_plan
                                    .as_ref()
                                    .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                                let decision = retirement_decision_for_removal(
                                    authority,
                                    *remove_reference,
                                    landing.clone(),
                                    archive,
                                    tip,
                                )?;
                                let completion = if let Some(archive) = archive {
                                    let proof = provenant_records::custody::ArchiveProof {
                                        id: archive.id.clone(),
                                        tip: archive.tip,
                                    };
                                    if !proof.valid_for(tip) {
                                        return Err(WorktreeError::IdentityChanged);
                                    }
                                    provenant_records::custody::RemovalEvidence::ExplicitDiscard {
                                        archive: Some(proof),
                                    }
                                } else {
                                    let evidence = landing
                                        .as_ref()
                                        .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                                    revalidate_named_landing_evidence(
                                        context,
                                        entry.branch.as_ref(),
                                        tip,
                                        evidence,
                                        cancel,
                                    )?;
                                    provenant_records::custody::RemovalEvidence::Landing {
                                        evidence: evidence.clone(),
                                    }
                                };
                                retirement_completion = Some(completion);
                                let owner = load_owner(verified)?;
                                let lane = WorktreeInfo {
                                    warnings: Vec::new(),
                                    path: path.to_path_buf(),
                                    branch: entry
                                        .branch
                                        .as_ref()
                                        .map(|branch| branch.as_str().to_owned()),
                                    head: tip,
                                    dirty: WorktreeCondition::Clean,
                                    owner: Ok(owner.clone()),
                                    primary: false,
                                    reused: false,
                                    occupancy: Occupancy::Available,
                                    lane: None,
                                    attempt: None,
                                    base: None,
                                }
                                .with_owner_identity();
                                retirement_record = Some(super::gc::begin_worktree_retirement(
                                    context, port, &lane, verified, decision, cancel,
                                )?);
                            }
                            Ok(())
                        },
                    );
                    let removed = match result {
                        Ok(removed) => removed,
                        Err(error) => {
                            if let (Some((port, _)), Some(record)) =
                                (retirement, retirement_record.as_ref())
                            {
                                super::gc::fail_worktree_retirement(
                                    port,
                                    record,
                                    &canonical,
                                    error.to_string(),
                                )?;
                            }
                            return Err(error);
                        }
                    };
                    let retirement_completion = retirement_completion;
                    let (retirement_record, finish_error) = match (
                        retirement,
                        retirement_record,
                        retirement_completion.as_ref(),
                    ) {
                        (Some((port, _)), Some(record), Some(completion)) => {
                            match super::gc::finish_worktree_retirement(
                                port,
                                &record,
                                &removed.info.path,
                                completion.clone(),
                            ) {
                                Ok(record) => (Some(record), None),
                                Err(error) => (Some(record), Some(error)),
                            }
                        }
                        (Some(_), None, _) => (None, Some(WorktreeError::RegistrationUnconfirmed)),
                        (Some(_), Some(record), None) => {
                            (Some(record), Some(WorktreeError::RegistrationUnconfirmed))
                        }
                        (None, _, _) => (None, None),
                    };
                    Ok::<_, WorktreeError>((
                        removed,
                        retirement_record,
                        retirement_completion,
                        finish_error,
                    ))
                };
                // `remove_tree` rechecks this tip under the worktree lock, so
                // a commit made after the caller's check cannot be removed.
                if expected_head.is_some_and(|expected| expected != tip) {
                    return Err(WorktreeError::IdentityChanged);
                }
                let Some(branch) = &entry.branch else {
                    let target = LandingTarget {
                        reference: Some(integration.clone()),
                        tip: integration_tip,
                    };
                    if !discard && !landed::landed_on(context, tip, &target, cancel)? {
                        return Err(WorktreeError::DetachedUnmerged { head: tip });
                    }
                    let landing = (!discard).then(|| provenant_records::custody::LandedEvidence {
                        predicate: provenant_records::custody::LandingPredicate::Landed,
                        source: provenant_records::custody::LandingSource::IntegrationTarget {
                            reference: integration.as_str().to_owned(),
                            commit: integration_tip,
                        },
                    });
                    let plan = retirement.map(|_| (false, landing));
                    let (mut removed, _, _, finish_error) = remove_named(plan)?;
                    if let Some(archive) = removed.archive.take() {
                        outcome.archives.push(archive);
                    }
                    outcome.removed.push(removed.info.clone());
                    detached.push(removed);
                    if let Some(error) = finish_error {
                        return Err(error);
                    }
                    return Ok(outcome);
                };
                if branch_tips.get(branch) != Some(&tip) {
                    return Err(WorktreeError::IdentityChanged);
                }
                let disposition = keep_disposition(
                    context,
                    branch,
                    tip,
                    PruneRange {
                        integration: &integration,
                        tip: integration_tip,
                    },
                    Policy::Named { discard },
                    cancel,
                );
                // An explicit discard settles under its own authority and archive
                // proof, even when the branch has also landed.
                let disposition = match disposition {
                    Disposition::Merged if discard => Disposition::Discard,
                    other => other,
                };
                // A dirty or live worktree fails here, before any branch changes.
                let plan = if retirement.is_none() {
                    None
                } else if discard {
                    Some((true, None))
                } else if matches!(disposition, Disposition::Merged) {
                    Some((
                        true,
                        Some(provenant_records::custody::LandedEvidence {
                            predicate: provenant_records::custody::LandingPredicate::Landed,
                            source: provenant_records::custody::LandingSource::IntegrationTarget {
                                reference: integration.as_str().to_owned(),
                                commit: integration_tip,
                            },
                        }),
                    ))
                } else {
                    let refs = retained_refs(context, Some(branch), None, &[], cancel)?;
                    let evidence = match removal_evidence(context, tip, &refs, cancel)? {
                        LandingAssessment::Proven(evidence) => evidence,
                        _ => {
                            return Err(WorktreeError::UnprovenLanding {
                                branch: branch.as_str().to_owned(),
                            });
                        }
                    };
                    Some((false, Some(evidence)))
                };
                let (mut removed, record, completion, finish_error) = remove_named(plan)?;
                if let Some(archive) = removed.archive.take() {
                    outcome.archives.push(archive);
                }
                outcome.removed.push(removed.info.clone());
                if let Some(error) = finish_error {
                    detached.push(removed);
                    return Err(error);
                }
                let settled = settle_branch(
                    context,
                    branch,
                    tip,
                    disposition,
                    completion.as_ref().and_then(|completion| match completion {
                        provenant_records::custody::RemovalEvidence::Landing { evidence } => {
                            Some(evidence)
                        }
                        _ => None,
                    }),
                    None,
                    cancel,
                    &mut outcome,
                );
                let completion = settled
                    .as_ref()
                    .ok()
                    .and_then(|evidence| evidence.as_ref())
                    .map(
                        |evidence| provenant_records::custody::RemovalEvidence::Landing {
                            evidence: evidence.clone(),
                        },
                    )
                    .or(completion);
                let reference_removed = outcome
                    .pruned_refs
                    .iter()
                    .any(|name| name == branch.short_name())
                    || outcome
                        .discarded
                        .iter()
                        .any(|discarded| discarded.branch == branch.short_name());
                let retirement_update = match (retirement, record.as_ref(), completion.as_ref()) {
                    (Some((port, _)), Some(record), Some(completion)) => {
                        Some(super::gc::finish_reference_retirement(
                            port,
                            record,
                            reference_removed,
                            completion.clone(),
                        ))
                    }
                    (Some(_), _, _) => Some(Err(WorktreeError::RegistrationUnconfirmed)),
                    (None, _, _) => None,
                };
                detached.push(removed);
                settled?;
                if let Some(update) = retirement_update {
                    update?;
                }
            }
            WorktreeRemove::Merged { integration, scope } => {
                if retirement.is_none() {
                    return Err(WorktreeError::RegistrationUnconfirmed);
                }
                let (integration, integration_tip) =
                    pin_integration(context, &integration, cancel)?;
                let branch_tips = read_branch_tips(context, cancel)?;
                let mut branches = BTreeMap::new();
                match scope {
                    PruneScope::Branches(names) => {
                        if names.is_empty() || names.len() > MAX_PRUNE_BRANCHES {
                            return Err(WorktreeError::InvalidRequest);
                        }
                        for name in names {
                            let branch = GitRefName::branch(name)
                                .map_err(|_| WorktreeError::InvalidRequest)?;
                            if branches.insert(branch, ()).is_some() {
                                return Err(WorktreeError::InvalidRequest);
                            }
                        }
                    }
                    PruneScope::Since(bound) => {
                        if !is_ancestor(context, bound, integration_tip, cancel)? {
                            return Err(WorktreeError::InvalidRequest);
                        }
                        // Scope ancestry-proven tips to the pinned graph delta.
                        // Squash merges lack exact-head proof here and stay put.
                        let target = LandingTarget {
                            reference: Some(integration.clone()),
                            tip: integration_tip,
                        };
                        for (branch, tip) in &branch_tips {
                            if landed::landed_on(context, *tip, &target, cancel)?
                                && !is_ancestor(context, *tip, bound, cancel)?
                            {
                                branches.insert(branch.clone(), ());
                            }
                        }
                        if branches.len() > MAX_PRUNE_BRANCHES {
                            return Err(WorktreeError::InvalidRequest);
                        }
                    }
                }
                for branch in branches.keys() {
                    remove_merged_candidate(
                        context,
                        branch,
                        PruneRange {
                            integration: &integration,
                            tip: integration_tip,
                        },
                        &entries,
                        &branch_tips,
                        cancel,
                        &mut outcome,
                        &mut detached,
                        output,
                        retirement,
                    )?;
                }
            }
        }
        Ok(outcome)
    })();
    for removed in detached {
        if let Some(cache) = removed.lane_cache.as_deref()
            && let Err(error) = crate::cache::prune_worktree_cargo_cache(context.home, cache)
        {
            warn_cache_removal(&error);
        }
    }
    result
}
