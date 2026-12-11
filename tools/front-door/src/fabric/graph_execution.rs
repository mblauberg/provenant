// Capture only PATH, never the credential-bearing delivery environment.
impl super::Factory {
    pub(crate) fn requester_lane_path(&self) -> Result<Vec<u8>, FacadeError> {
        use std::os::unix::ffi::OsStringExt;
        let Some(git) = self
            .host_launch
            .as_ref()
            .map(|host| host.git.clone())
            .or_else(provenant_os::git::git_executable)
        else {
            return Err(FacadeError::io("capture requester PATH"));
        };
        let binding = provenant_config::registered_projects(&self.context.roots)
            .map_err(|_| FacadeError::io("capture requester PATH"))?
            .into_iter()
            .find(|binding| binding.project_id() == self.context.identity.project);
        let cancel = CancelToken::new();
        let utility = provenant_confinement::UtilityRuntime::read_only(
            &git,
            self.context.roots.state.as_path(),
        )
        .map_err(|_| FacadeError::io("capture requester PATH"))?;
        let path = provenant_cli::run::filtered_requester_lane_path(
            self.host_launch.as_ref(),
            &self.cwd,
            &self.cwd,
            &utility,
            &self.executor,
            &cancel,
            binding.as_ref(),
        )
        .map_err(|_| FacadeError::io("capture requester PATH"))?;
        Ok(path.path().to_os_string().into_vec())
    }
}

use super::*;
use serde_json::Value;

/// The host must hold exclusive writer custody for this entire transaction.
pub(super) trait HygieneTransaction {
    /// Return the exact committed formatter head if a prior invocation of this
    /// persisted operation already committed and the worktree is still clean.
    fn reconcile_commit(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn head(&mut self) -> Result<String, String>;
    /// Includes staged, unstaged and untracked paths, without touching them.
    fn has_edits(&mut self) -> Result<bool, String>;
    fn format(&mut self) -> Result<(), String>;
    /// Commit only the formatter's changes, checking the head and custody again.
    fn commit_format(&mut self, expected_head: &str) -> Result<(), String>;
}

/// Run hygiene while preserving the attempt's input head and its handoff.
/// The diagnostic is separate from the handoff so an operational failure
/// cannot erase the writer's retained instructions.
pub(super) fn run_hygiene(
    transaction: &mut impl HygieneTransaction,
    input_head: &str,
    expected_head: &str,
    handoff: Option<String>,
) -> (provenant_records::graph::HygieneOutcome, Option<String>) {
    use provenant_records::graph::{HygieneOutcome, HygieneOutcomeKind};

    let mut outcome = HygieneOutcome {
        kind: HygieneOutcomeKind::Error,
        before_head: Some(input_head.to_owned()),
        after_head: None,
        handoff,
    };
    let result = (|| {
        if let Some(reconciled_head) = transaction.reconcile_commit()? {
            outcome.before_head = Some(expected_head.to_owned());
            outcome.after_head = Some(reconciled_head);
            outcome.kind = HygieneOutcomeKind::Clean;
            return Ok(());
        }
        let writer_head = transaction.head()?;
        outcome.before_head = Some(writer_head.clone());
        outcome.after_head = Some(writer_head.clone());
        if writer_head != expected_head {
            return Err("retained writer head changed after its attempt settled".into());
        }
        if transaction.has_edits()? {
            outcome.kind = HygieneOutcomeKind::UncommittedEdits;
        } else if writer_head == input_head {
            outcome.kind = HygieneOutcomeKind::NoCommit;
        } else {
            transaction.format()?;
            if transaction.has_edits()? {
                transaction.commit_format(&writer_head)?;
                let formatted_head = transaction.head()?;
                outcome.after_head = Some(formatted_head.clone());
                if formatted_head == writer_head || transaction.has_edits()? {
                    return Err("formatter commit did not leave a clean new head".into());
                }
            }
            outcome.kind = HygieneOutcomeKind::Clean;
        }
        Ok::<(), String>(())
    })();
    (outcome, result.err())
}

/// The effective writer-dirty setting and the layer that set it, read once at
/// graph submission. An unreadable host config is advisory: warn and use the
/// compiled default (`wip_commit`) rather than refusing to observe the setting.
fn writer_dirty_setting(
    factory: &super::Factory,
) -> provenant_run::writer_dirty::ResolvedWriterDirty {
    let (value, source) = match provenant_cli::config_reads::read_for(&factory.context.roots, "run")
    {
        Ok(config) => match config.knobs.get(provenant_run::writer_dirty::KNOB) {
            Some(knob) => (
                knob.value.as_str().map(str::to_owned),
                knob.source.layer.as_str().to_owned(),
            ),
            None => (None, "default".to_owned()),
        },
        Err(error) => {
            let safe = provenant_records::diagnostic::safe_text(&error.to_string());
            provenant_records::warning::warn(provenant_records::warning::Warning::new(
                provenant_records::warning::CONFIG_UNAVAILABLE,
                format!("writer dirty setting unavailable ({safe}); using default wip_commit"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::CONFIG_UNAVAILABLE,
                ),
            ));
            (None, "default".to_owned())
        }
    };
    provenant_run::writer_dirty::ResolvedWriterDirty::resolve(value.as_deref(), &source)
}

/// Apply preflight writer outcomes to a submitted document. A node whose
/// launch condition is false never runs, so neither it nor anything under it
/// may receive a writer binding: doing so would eagerly bind a writer for a
/// node that checkpoint creation already skips (#4105). The guard is applied
/// before recursing so a false-`when` composite cannot leak a binding to its
/// members or loop body either.
fn apply_writer_outcomes(
    nodes: &mut [provenant_fabric_runtime::graph::GraphNode],
    outcomes: &std::collections::BTreeMap<String, (Option<String>, Option<String>)>,
) {
    use provenant_fabric_runtime::graph::AccessMode;
    for node in nodes {
        if !provenant_fabric_runtime::graph::when::holds(&node.when) {
            continue;
        }
        if node.access == AccessMode::WorktreeWrite
            && let Some((head, warning)) =
                node.worktree.as_ref().and_then(|path| outcomes.get(path))
        {
            if let Some(head) = head {
                node.wip_commit = Some(head.clone());
                if matches!(
                    node.source,
                    None | Some(provenant_fabric_runtime::graph::SourceBinding::Commit { .. })
                ) {
                    node.source = Some(provenant_fabric_runtime::graph::SourceBinding::Commit {
                        commit: head.clone(),
                    });
                }
            }
            if let Some(warning) = warning {
                node.writer_dirty_warning = Some(warning.clone());
            }
        }
        if let Some(composite) = &mut node.composite {
            apply_writer_outcomes(&mut composite.nodes, outcomes);
        }
        if let Some(body) = &mut node.loop_body {
            apply_writer_outcomes(&mut body.body, outcomes);
        }
    }
}

/// Preflight every existing writer worktree at graph submission, before any
/// plan node can spend tokens. An unheld dirty tree is adopted as a WIP commit
/// and warned with `WORKTREE_ADOPTED_DIRTY`; a tree another lane holds is
/// refused (boundary 2). WIP and continued-edit outcomes are recorded on the
/// node so they reach the graph events.
fn preflight_writer_worktrees(
    factory: &super::Factory,
    facts: &provenant_confinement::worktrees::RepoFacts,
    document: &mut provenant_fabric_runtime::graph::GraphDocument,
    expanded: &provenant_fabric_runtime::graph::GraphDocument,
    holder_key: &dyn Fn(provenant_core::AttemptId) -> Option<provenant_records::WorkKey>,
) -> Result<Vec<(String, String, provenant_run::writer_dirty::WriterRefusal)>, FacadeError> {
    use provenant_fabric_runtime::graph::AccessMode;
    use provenant_run::writer_dirty::{self, Preflight, WriterRefusal};
    let resolved = writer_dirty_setting(factory);
    let git =
        provenant_os::git::git_executable().ok_or_else(|| FacadeError::io("git for preflight"))?;
    let mut outcomes = std::collections::BTreeMap::new();
    let mut canonical_paths: std::collections::BTreeMap<std::path::PathBuf, String> =
        std::collections::BTreeMap::new();
    let mut aliases = Vec::new();
    let mut refusals = Vec::new();
    let mut pending_wip = Vec::new();
    for node in &expanded.nodes {
        // A node whose launch condition fails never runs, so it needs no
        // writer scope: its worktree is not inspected, and may be unset.
        if node.access != AccessMode::WorktreeWrite
            || !provenant_fabric_runtime::graph::when::holds(&node.when)
            || node
                .attempt
                .as_ref()
                .is_some_and(|spec| spec.new_worktree.is_some())
        {
            continue;
        }
        let Some(path) = node.worktree.as_deref() else {
            continue;
        };
        if outcomes.contains_key(path) {
            continue;
        }
        // A worktree that does not exist yet holds no edits. Its absence is
        // reported when the node starts, as before this preflight. Managed
        // worktrees live under the project's primary root, even from a linked
        // invocation checkout.
        if !factory.context.project_root.join(path).exists() {
            continue;
        }
        let writer = provenant_run::resolve_writer(
            factory.context.roots.state.as_path(),
            &factory.cwd,
            Path::new(path),
        )
        .map_err(run_error)?;
        let writer = match provenant_run::prepare_writer_with_facts(
            &writer,
            factory.context.roots.state.as_path(),
            factory.context.identity.project,
            facts,
        ) {
            Ok(writer) => writer,
            // The graph's normal binding records a detached writer as a node
            // refusal; there is no writable branch to preflight here.
            Err(provenant_run::RunError::Validation("writer needs a branch")) => continue,
            Err(error) => return Err(run_error(error)),
        };
        let canonical = writer.worktree.path().to_path_buf();
        if let Some(original) = canonical_paths.get(&canonical) {
            aliases.push((path.to_owned(), original.clone()));
            continue;
        }
        canonical_paths.insert(canonical, path.to_owned());
        // Another lane's edits in a shared worktree are that lane's work, not
        // leftovers: committing or moving them would act on someone else's
        // files. Boundary 2 refuses the whole graph instead of adopting them.
        let attached = writer.attached_lanes().map_err(run_error)?;
        if !attached.is_empty() {
            // Name the reservation's attempt and its exact reconcile command,
            // never an instruction to commit another lane's edits. A live
            // holder with no unambiguous attempt only gets a wait step.
            // Spec: docs/specs/run-launch.md#writer-binding
            let holder = writer.attached_holder().map_err(run_error)?;
            let key = holder.and_then(holder_key);
            refusals.push((
                node.id.clone(),
                path.to_owned(),
                WriterRefusal::held(&attached, path, holder, key.as_ref()),
            ));
            outcomes.insert(path.to_owned(), (None, None));
            continue;
        }
        let paths =
            writer
                .uncommitted_paths(&git)
                .map_err(|error| FacadeError::DispatchRefused {
                    fact: None,
                    disk: None,
                    reason: format!(
                        "cannot inspect writer worktree {path} before launch: {}",
                        provenant_records::diagnostic::safe_text(&error.to_string())
                    ),
                })?;
        match writer_dirty::preflight(&resolved, &paths) {
            Preflight::Clean => {
                outcomes.insert(path.to_owned(), (None, None));
            }
            Preflight::Refuse(reason) => {
                refusals.push((
                    node.id.clone(),
                    path.to_owned(),
                    WriterRefusal::dirty(reason),
                ));
                outcomes.insert(path.to_owned(), (None, None));
            }
            Preflight::WipCommit => {
                pending_wip.push((path.to_owned(), writer, paths));
                outcomes.insert(path.to_owned(), (None, None));
            }
            Preflight::ContinueInPlace(warning) => {
                provenant_records::warning::warn(
                    provenant_records::warning::Warning::new(
                        provenant_records::warning::PREFLIGHT_CONTINUE_IN_PLACE,
                        warning.clone(),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::PREFLIGHT_CONTINUE_IN_PLACE,
                        ),
                    )
                    .subject(path.to_owned()),
                );
                outcomes.insert(path.to_owned(), (None, Some(warning)));
            }
        }
    }
    if !refusals.is_empty() {
        return Ok(refusals);
    }
    if document.submission_patch.is_some()
        && (outcomes
            .values()
            .any(|(head, warning)| head.is_some() || warning.is_some())
            || !pending_wip.is_empty())
    {
        return Err(FacadeError::DispatchRefused {
            fact: None, disk: None,
            reason: "dirty writer preflight cannot update an already sealed submission; submit the original unsealed graph".into(),
        });
    }
    for (path, writer, paths) in pending_wip {
        let message = format!("WIP: graph submission {}", document.graph_id);
        let head = writer
            .commit_wip(&git, &message, &paths)
            .map_err(run_error)?;
        let commit = head.to_string();
        // An unheld tree is adopted as WIP: say so, naming the commit and the
        // setting (with its source) that chose this outcome.
        let warning = format!(
            "adopted unheld worktree {path} with uncommitted edits as WIP commit {commit}; set {} to refuse or continue_in_place to change this",
            resolved.setting()
        );
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::WORKTREE_ADOPTED_DIRTY,
                warning,
                provenant_records::warning::detected_source(
                    provenant_records::warning::WORKTREE_ADOPTED_DIRTY,
                ),
            )
            .subject(path.clone()),
        );
        // The typed warning is the record; do not set `writer_dirty_warning`
        // here, because that would mark the launch as tolerating further
        // edits. The WIP commit leaves a clean tree for the normal launch path.
        outcomes.insert(path, (Some(commit), None));
    }
    for (alias, original) in aliases {
        if let Some(outcome) = outcomes.get(&original).cloned() {
            outcomes.insert(alias, outcome);
        }
    }
    apply_writer_outcomes(&mut document.nodes, &outcomes);
    Ok(refusals)
}

/// The admission checks a fresh submission and `run --explain` share. Explain
/// must run these too, so an explanation that passes cannot be refused by the
/// launch's pre-attempt validation.
fn validate_static_submission(
    factory: &super::Factory,
    document: &provenant_fabric_runtime::graph::GraphDocument,
) -> Result<(), FacadeError> {
    if let Err(reason) =
        provenant_cli::route::validate_graph_exclusions(&document.exclude, &factory.context.roots)
    {
        return Err(FacadeError::DispatchRefused {
            reason,
            disk: None,
            fact: None,
        });
    }
    if document
        .nodes
        .iter()
        .any(provenant_fabric_runtime::graph::GraphNode::has_host_writer_preflight)
    {
        return Err(FacadeError::field("worktree"));
    }
    provenant_fabric_runtime::graph::patch::validate_submission_snapshot(
        document,
        &factory.context.config.graph.limits,
        factory.context.port_table.worktree_layout.clone(),
    )
    .map_err(super::interface::graph_patch_error)?;
    Ok(())
}

pub(crate) fn validate_new_submission(
    factory: &super::Factory,
    document: &provenant_fabric_runtime::graph::GraphDocument,
    expanded: &provenant_fabric_runtime::graph::GraphDocument,
    facts: &provenant_confinement::worktrees::RepoFacts,
) -> Result<(), FacadeError> {
    validate_static_submission(factory, document)?;
    validate_delivery_targets(factory, expanded, facts, false)
}

/// The read-only form of the same checks for `run --explain`. It must not
/// allocate product state or a writer Git home, so it reads the checkout
/// branch directly and checks a protected target with the command's one
/// resolved port table.
pub(crate) fn validate_explain_submission(
    factory: &super::Factory,
    document: &provenant_fabric_runtime::graph::GraphDocument,
    expanded: &provenant_fabric_runtime::graph::GraphDocument,
) -> Result<(), FacadeError> {
    validate_static_submission(factory, document)?;
    // One context for this read-only validation, resolved when a target check
    // first needs it and shared by the rest. Use the command's one resolved
    // port table so a host-layer declaration is visible here just as it is to
    // launch; a project-only table would make explain refuse a graph launch
    // admits.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let ports = &factory.context.port_table;
    let forge =
        provenant_run::ForgeOnce::new(factory.context.roots.state.as_path(), &factory.cwd, ports);
    if let Some(branch) = &document.integration_branch {
        provenant_run::HostDeliveryContext::validate_integration_target_read_only(
            &factory.cwd,
            branch,
            forge.get().map_err(run_error)?,
        )
        .map_err(run_error)?;
    }
    for node in &expanded.nodes {
        if !provenant_fabric_runtime::graph::when::holds(&node.when) {
            continue;
        }
        if let Some(provenant_records::run::DeliveryMode::Integrate(target)) = &node.delivery {
            provenant_run::HostDeliveryContext::validate_integration_target_read_only(
                &factory.cwd,
                target,
                forge.get().map_err(run_error)?,
            )
            .map_err(run_error)?;
        }
        if node.provision_worktree {
            continue;
        }
        if node.delivery == Some(provenant_records::run::DeliveryMode::Push) {
            let path = node
                .worktree
                .as_deref()
                .ok_or_else(|| FacadeError::field("worktree"))?;
            provenant_run::HostDeliveryContext::validate_integration_target_read_only(
                &factory.cwd,
                &read_only_worktree_branch(factory, node, path)?,
                forge.get().map_err(run_error)?,
            )
            .map_err(run_error)?;
        }
        if let Some(provenant_records::run::DeliveryMode::Integrate(target)) = &node.delivery
            && !target.starts_with(&format!(
                "{}/",
                forge.get().map_err(run_error)?.remote.value
            ))
            && let Some(path) = node.worktree.as_deref()
            && read_only_worktree_branch(factory, node, path)? == *target
        {
            return Err(FacadeError::DispatchRefused {
                fact: None,
                disk: None,
                reason: format!(
                    "worktree {path} is on the integration branch {target}; create it with `git worktree add -b batch/work PATH BASE`"
                ),
            });
        }
    }
    Ok(())
}

/// Read a writer checkout's branch from its Git directory without opening a
/// writer home or product state.
fn read_only_worktree_branch(
    factory: &super::Factory,
    node: &provenant_fabric_runtime::graph::GraphNode,
    path: &str,
) -> Result<String, FacadeError> {
    if let Some(new) = node
        .attempt
        .as_ref()
        .and_then(|spec| spec.new_worktree.as_ref())
    {
        return Ok(new.branch.clone());
    }
    let given = Path::new(path);
    let worktree = if given.is_absolute() {
        given.to_path_buf()
    } else {
        factory.context.project_root.join(given)
    };
    if !worktree.is_dir() {
        return Err(FacadeError::WorktreeMissing {
            path: Some(worktree.to_string_lossy().into_owned()),
            node: Some(node.id.clone()),
        });
    }
    let marker = worktree.join(".git");
    let gitdir = if marker.is_dir() {
        marker
    } else {
        let text = std::fs::read_to_string(&marker).map_err(|_| FacadeError::field("worktree"))?;
        let line = text
            .trim()
            .strip_prefix("gitdir:")
            .ok_or_else(|| FacadeError::field("worktree"))?
            .trim();
        let directory = PathBuf::from(line);
        if directory.is_absolute() {
            directory
        } else {
            worktree.join(directory)
        }
    };
    let head =
        std::fs::read_to_string(gitdir.join("HEAD")).map_err(|_| FacadeError::field("worktree"))?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
        .ok_or_else(|| FacadeError::DispatchRefused {
            fact: Some(
                provenant_fabric_runtime::coordination::facade::DispatchRefusalFact::DetachedWriter,
            ),
            disk: None,
            reason: "writer needs a branch".into(),
        })
}

/// Refuse a graph whose delivery target is checked out in the writer's own
/// worktree, because compare-and-swap cannot advance it. A host-provisioned
/// writer has no branch until provisioning, so it is skipped here and the
/// checkout is verified when the host creates it.
pub(crate) fn validate_delivery_targets(
    factory: &super::Factory,
    expanded: &provenant_fabric_runtime::graph::GraphDocument,
    facts: &provenant_confinement::worktrees::RepoFacts,
    admitted: bool,
) -> Result<(), FacadeError> {
    use provenant_fabric_runtime::graph::GraphNode;
    // One context for all delivery-target checks in this validation.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let ports = provenant_config::PortTable::read_for(
        Some(factory.cwd.as_path()),
        factory.context.roots.state.as_path(),
    )
    .map_err(|error| FacadeError::io(error.to_string()))?;
    let forge =
        provenant_run::ForgeOnce::new(factory.context.roots.state.as_path(), &factory.cwd, &ports);
    let writer_branch = |node: &GraphNode, path: &str| -> Result<String, FacadeError> {
        if let Some(new) = node
            .attempt
            .as_ref()
            .and_then(|spec| spec.new_worktree.as_ref())
        {
            return Ok(new.branch.clone());
        }
        let writer = provenant_run::resolve_writer(
            factory.context.roots.state.as_path(),
            &factory.cwd,
            Path::new(path),
        )
        .map_err(run_error)
        .map_err(|error| error.with_node(node.id.as_str()))?;
        let writer = provenant_run::prepare_writer_with_facts(
            &writer,
            factory.context.roots.state.as_path(),
            factory.context.identity.project,
            facts,
        )
        .map_err(run_error)
        .map_err(|error| error.with_node(node.id.as_str()))?;
        Ok(writer
            .branch
            .as_str()
            .trim_start_matches("refs/heads/")
            .to_owned())
    };
    for node in &expanded.nodes {
        if !provenant_fabric_runtime::graph::when::holds(&node.when) {
            continue;
        }
        if let Some(provenant_records::run::DeliveryMode::Integrate(target)) = &node.delivery {
            provenant_run::HostDeliveryContext::validate_integration_target(
                &factory.cwd,
                target,
                forge.get().map_err(run_error)?,
            )
            .map_err(run_error)?;
        }
        // A planned writer cannot be on either branch until the host creates
        // its checkout; provisioning verifies the actual branch and head.
        if admitted || node.provision_worktree {
            continue;
        }
        if node.delivery == Some(provenant_records::run::DeliveryMode::Push) {
            let path = node
                .worktree
                .as_deref()
                .ok_or_else(|| FacadeError::field("worktree"))?;
            provenant_run::HostDeliveryContext::check_delivery_branch(
                &factory.cwd,
                &writer_branch(node, path)?,
                forge.get().map_err(run_error)?,
            )
            .map_err(|_| FacadeError::ConfinementRefused { resource: None })?;
        }
        // A local target checked out in the writer's own worktree cannot be
        // advanced by compare-and-swap, so refuse the graph before any attempt
        // rather than at delivery.
        if let Some(provenant_records::run::DeliveryMode::Integrate(target)) = &node.delivery
            && !target.starts_with(&format!(
                "{}/",
                forge.get().map_err(run_error)?.remote.value
            ))
            && let Some(path) = node.worktree.as_deref()
            && writer_branch(node, path)? == *target
        {
            return Err(FacadeError::DispatchRefused {
                fact: None,
                disk: None,
                reason: format!(
                    "worktree {path} is on the integration branch {target}; create it with `git worktree add -b batch/work PATH BASE`"
                ),
            });
        }
    }
    Ok(())
}

/// Called once, as soon as a submitted graph's first checkpoint is saved.
pub(crate) type Announce<'a> = &'a dyn Fn(
    &provenant_fabric_runtime::graph::GraphDocument,
    &provenant_fabric_runtime::graph::GraphCheckpoint,
);

/// A journal that announces the first saved checkpoint.
struct AnnouncingJournal<'a, J> {
    journal: &'a mut J,
    document: &'a provenant_fabric_runtime::graph::GraphDocument,
    announce: Option<Announce<'a>>,
}
impl<J: provenant_fabric_runtime::graph::GraphJournal> provenant_fabric_runtime::graph::GraphJournal
    for AnnouncingJournal<'_, J>
{
    type Error = J::Error;
    fn load(
        &mut self,
        graph_id: &str,
    ) -> Result<Option<provenant_fabric_runtime::graph::GraphCheckpoint>, Self::Error> {
        self.journal.load(graph_id)
    }
    fn save(
        &mut self,
        checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
    ) -> Result<(), Self::Error> {
        self.journal.save(checkpoint)?;
        if let Some(announce) = self.announce.take() {
            announce(self.document, checkpoint);
        }
        Ok(())
    }
    fn apply_cancellation(
        &mut self,
        document: &provenant_fabric_runtime::graph::GraphDocument,
        checkpoint: &mut provenant_fabric_runtime::graph::GraphCheckpoint,
    ) -> Result<bool, Self::Error> {
        self.journal.apply_cancellation(document, checkpoint)
    }
}

pub(super) fn cancellation_receipt(
    mut run: provenant_fabric_runtime::graph::GraphRun,
    request_id: String,
) -> provenant_fabric_runtime::graph::GraphRun {
    run.checkpoint.cancellation_request_receipt =
        Some(provenant_fabric_runtime::graph::CancellationRequestReceipt { request_id });
    run
}

/// Discover pending journals and check deadlines under the same lock as explicit advance.
pub(crate) fn tick_graphs(
    resolved: &crate::roots::Resolved,
    now: provenant_core::WallTime,
    workers: &'static dyn WorkerObserver,
    deadline: provenant_core::Deadline,
) -> Result<crate::tick::Graphs, Box<dyn std::error::Error>> {
    use provenant_fabric_runtime::graph::{FileJournal, GraphJournal};
    let mut report = super::queue_scheduler::reconcile_controls_before_tick(resolved, workers);
    let directory =
        provenant_config::private_directory(&resolved.roots.state.as_path().join("tick"), true)?;
    let mut cursor =
        crate::tick::read_cursor(&directory, "graphs").map_err(std::io::Error::other)?;
    let config = provenant_cli::config_reads::read_for(&resolved.roots, "tick")?;
    let subject_budget = config
        .knobs
        .get("domains.tick.subject_budget_seconds")
        .and_then(|entry| entry.value.as_u64())
        .unwrap_or(10);
    let subject_budget = provenant_core::DurationMicros::from_seconds(subject_budget)
        .unwrap_or(provenant_core::DurationMicros::ZERO);
    let mut subjects = Vec::new();
    for binding in provenant_config::registered_projects(&resolved.roots)? {
        let project = binding.project_id();
        match FileJournal::pending_graph_ids(&resolved.roots.state, project) {
            Ok(ids) => subjects.extend(
                ids.into_iter()
                    .map(|id| (format!("{project}/{id}"), binding.clone(), id)),
            ),
            Err(error) => report.errors.push(format!("{project}: {error}")),
        }
    }
    let due: Vec<String> = subjects.iter().map(|(key, _, _)| key.clone()).collect();
    cursor.forget_but(&due);
    let mut rested = false;
    let order = cursor.order(&due);
    subjects.sort_by_key(|(key, _, _)| {
        order
            .iter()
            .position(|item| item == key)
            .unwrap_or(usize::MAX)
    });
    for (key, binding, id) in subjects {
        if deadline.is_expired(SystemClock::new().mono_now()) {
            break;
        }
        // A graph that advanced nothing on its last visit waits, for `REST_SECONDS`, until
        // its checkpoint changes. The pass spends its budget on the rest. The stamp is
        // taken before the visit, so a save during it ends the rest.
        let stamp = checkpoint_stamp(&resolved.roots.state, binding.project_id(), &id);
        if cursor.skip_if_resting(&key, now, &stamp) {
            rested = true;
            continue;
        }
        let subject_deadline = deadline.child(SystemClock::new().mono_now(), subject_budget);
        let retry_subject = std::cell::Cell::new(false);
        let noted = std::cell::Cell::new(crate::tick::Visit::Nothing);
        macro_rules! skip_subject {
            () => {{
                cursor.advance(&key, false);
                if let Err(error) =
                    crate::tick::publish(&directory, "cursor-graphs.json", "tick-cursor", &cursor)
                {
                    report.warnings.push(format!("cursor: {error}"));
                }
                continue;
            }};
        }
        let project = binding.project_id();
        // A retired project keeps its registration but is fenced out of all
        // scheduling until `provenant adopt project:ID` removes the fence.
        match provenant_config::project_is_retired(&resolved.roots, project) {
            Ok(true) => skip_subject!(),
            Ok(false) => {}
            Err(error) => {
                report.errors.push(format!(
                    "{project}: project disposition fence unavailable: {error}"
                ));
                skip_subject!();
            }
        }
        // One presence classification for all scheduling. A permission or I/O
        // error is unreachable with a bounded retry, not a false `Present`, and
        // a condition is reported once per registration incarnation.
        let retry =
            provenant_core::DurationMicros::from_seconds(provenant_config::PROJECT_RETRY_SECONDS)
                .unwrap_or(provenant_core::DurationMicros::ZERO);
        let (presence, incarnation) =
            match provenant_config::project_presence(&resolved.roots, &binding, now, retry) {
                Ok(classified) => classified,
                Err(error) => {
                    report
                        .errors
                        .push(format!("{project}: project presence unavailable: {error}"));
                    skip_subject!();
                }
            };
        match presence {
            provenant_config::ProjectPresence::Unreachable { error, retry_at }
                if now < retry_at =>
            {
                provenant_records::warning::warn(
                    provenant_records::warning::Warning::new(
                        provenant_records::warning::PROJECT_UNAVAILABLE,
                        format!(
                            "project {project} is unreachable ({error}); skipping until {retry_at}"
                        ),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::PROJECT_UNAVAILABLE,
                        ),
                    )
                    .subject(incarnation.key())
                    .once_per_change(),
                );
                skip_subject!();
            }
            provenant_config::ProjectPresence::Absent { since } => {
                provenant_records::warning::warn(
                    provenant_records::warning::Warning::new(
                        provenant_records::warning::PROJECT_UNAVAILABLE,
                        format!("project {project} is absent since {since}; skipping"),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::PROJECT_UNAVAILABLE,
                        ),
                    )
                    .subject(incarnation.key())
                    .once_per_change(),
                );
                skip_subject!();
            }
            // Present, or an unreachable checkout whose retry window elapsed:
            // probe its pending graphs again this pass.
            provenant_config::ProjectPresence::Present
            | provenant_config::ProjectPresence::Unreachable { .. } => {}
        }
        let result = (|| -> Result<bool, Box<dyn std::error::Error>> {
            let checkpoint =
                FileJournal::read_checkpoint_for_tick(&resolved.roots.state, project, &id)?;
            let Some(checkpoint) = checkpoint else {
                // An absent checkpoint, or a corrupt one already quarantined
                // by an earlier tick, reaches this branch. The strict read
                // matches Ok(None) only for the absent case (a corrupt
                // record stays an error there), so the pending marker is
                // retired only for a genuinely absent checkpoint.
                if matches!(
                    FileJournal::read_checkpoint(&resolved.roots.state, project, &id),
                    Ok(None)
                ) {
                    let clock = SystemClock::new();
                    let cancel = CancelToken::new();
                    match FileJournal::open(
                        &resolved.roots.state,
                        project,
                        &id,
                        WaitBudget::nonblocking(clock.mono_now()),
                        &cancel,
                        &clock,
                    ) {
                        Ok(mut journal) => journal.clear_stale_pending()?,
                        Err(error) if error.is_lock_timeout() => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                return Ok(false);
            };
            let due_at_start = checkpoint.cancelled || graph_wake_due(&checkpoint, now);
            let clock = SystemClock::new();
            let cancel = CancelToken::new();
            let mut journal = match FileJournal::open(
                &resolved.roots.state,
                project,
                &id,
                WaitBudget::nonblocking(clock.mono_now()),
                &cancel,
                &clock,
            ) {
                Ok(journal) => journal,
                Err(error) if error.is_lock_timeout() => {
                    retry_subject.set(true);
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            };
            let Some(mut checkpoint) = journal.load(&id)? else {
                return Ok(false);
            };
            // Execution can be rebound to another worktree by a manual
            // resume, so resolve it only after acquiring journal custody.
            let Some(execution) =
                FileJournal::pending_execution(&resolved.roots.state, project, &id)?
            else {
                journal.clear_stale_pending()?;
                return Ok(false);
            };
            match std::fs::metadata(&execution.directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if graph_auto_settle::settle_removed_worktree(
                        &resolved.roots.state,
                        project,
                        &id,
                        &mut checkpoint,
                        &mut journal,
                        &clock,
                        &cancel,
                    )? {
                        report.warnings.push(format!(
                            "graph {id}: settled: {}",
                            graph_auto_settle::AUTO_SETTLE_REASON
                        ));
                        return Ok(false);
                    }
                    let reason = format!(
                        "graph {id}: worktree is missing; restore it or run `provenant stop NAME`"
                    );
                    if FileJournal::read_advance_note(&resolved.roots.state, project, &id)?
                        .as_deref()
                        != Some(reason.as_str())
                    {
                        FileJournal::set_advance_note(
                            &resolved.roots.state,
                            project,
                            &id,
                            Some(&reason),
                        )?;
                        report.warnings.push(reason);
                    }
                    // Restoring the worktree does not change the checkpoint.
                    noted.set(crate::tick::Visit::Transient);
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            let wall = clock.wall_now()?;
            if !due_at_start || !graph_wake_due(&checkpoint, wall) {
                // A cancelled graph with nothing left to settle has nothing to advance.
                if checkpoint.cancelled {
                    journal.clear_stale_pending()?;
                }
                noted.set(not_due_visit(&checkpoint, wall));
                return Ok(false);
            }
            drop(journal);
            let context =
                Context::open(resolved.roots.clone(), &resolved.home, &execution.directory)?;
            if context.identity.project != project || context.in_lane {
                return Err(EdgeError::Invalid.into());
            }
            let seconds = match provenant_config::read_knobs(&resolved.roots) {
                Ok(config) => config
                    .knobs
                    .get("domains.tick.subject_budget_seconds")
                    .and_then(|knob| knob.value.as_u64())
                    .unwrap_or(10),
                Err(error) => {
                    report.warnings.push(format!(
                        "tick subject budget unavailable: {error}; using default 10 seconds"
                    ));
                    10
                }
            };
            let budget = WaitBudget::up_to(
                clock.mono_now(),
                provenant_core::DurationMicros::from_micros(seconds.saturating_mul(1_000_000)),
            )
            .cap_at(subject_deadline.as_mono_time());
            let mut factory = Factory {
                project_attribution: crate::usage::attribution_enabled(&context.roots),
                context,
                clock: SystemClock::new(),
                backoff: ThreadPause,
                executor: SystemExecutor::new(4)?,
                home: resolved.home.clone(),
                cwd: execution.directory.clone(),
                assets: resolved.assets.clone(),
                host_launch: None,
                workers,
            };
            match super::unified::graph_wait::wake_in_host(
                &mut factory,
                budget,
                &cancel,
                super::progress::WakeSubjectRef::Graph {
                    project,
                    id: id.clone(),
                },
                super::progress::WakeReason::Tick,
            ) {
                super::progress::WakeOutcome::Advanced { .. } => Ok(true),
                super::progress::WakeOutcome::Skipped { code } => {
                    Err(std::io::Error::other(code).into())
                }
                super::progress::WakeOutcome::Busy { .. }
                | super::progress::WakeOutcome::OverBudget { .. } => {
                    retry_subject.set(true);
                    Ok(false)
                }
                _ => Ok(false),
            }
        })();
        let visit = match &result {
            Ok(true) => crate::tick::Visit::Advanced,
            Err(_) => crate::tick::Visit::Transient,
            Ok(false) if retry_subject.get() => crate::tick::Visit::Busy,
            Ok(false) => noted.get(),
        };
        match result {
            Ok(true) => {
                report.advanced += 1;
                if let Err(error) =
                    FileJournal::set_advance_note(&resolved.roots.state, project, &id, None)
                {
                    report.errors.push(format!("{project}/{id}: {error}"));
                }
            }
            Ok(false) => {}
            Err(error) => {
                let reason = error.to_string();
                if !error.is::<provenant_fabric_runtime::graph::UnreadableCheckpointNotice>() {
                    let _ = FileJournal::set_advance_note(
                        &resolved.roots.state,
                        project,
                        &id,
                        Some(&reason),
                    );
                }
                report.errors.push(format!("{project}/{id}: {reason}"));
            }
        }
        // A graph that overran its budget with nothing to show rests, so it cannot take
        // every pass from the others; one that advanced is retried first.
        let overran = subject_deadline.is_expired(SystemClock::new().mono_now());
        cursor.finish(&key, now, stamp, visit, overran);
        if let Err(error) =
            crate::tick::publish(&directory, "cursor-graphs.json", "tick-cursor", &cursor)
        {
            report.warnings.push(format!("cursor: {error}"));
        }
    }
    if rested
        && let Err(error) =
            crate::tick::publish(&directory, "cursor-graphs.json", "tick-cursor", &cursor)
    {
        report.warnings.push(format!("cursor: {error}"));
    }
    if deadline.is_expired(SystemClock::new().mono_now()) {
        return Ok(report);
    }
    let queue_report = super::queue_scheduler::tick_queues(resolved, now, workers);
    report.advanced += queue_report.advanced;
    report.errors.extend(queue_report.errors);
    report.warnings.extend(queue_report.warnings);
    Ok(report)
}

/// Changes whenever the graph's checkpoint is saved, so any save ends a rest.
fn checkpoint_stamp(
    state: &provenant_core::StateRoot,
    project: provenant_core::ProjectId,
    id: &str,
) -> String {
    use provenant_fabric_runtime::graph::FileJournal;
    use std::os::unix::fs::MetadataExt;
    FileJournal::observation_paths(state, project, id)
        .ok()
        .and_then(|paths| std::fs::metadata(paths.get(1)?).ok())
        .map_or_else(String::new, |meta| {
            format!("{}:{}:{}", meta.len(), meta.mtime(), meta.mtime_nsec())
        })
}

/// Work the checkpoint alone shows is due: a queued steer, or a timer that has run
/// out. `wake_at` is the earliest of the graph's timers, launch-retry backoffs
/// included. A cancelled graph has no timers.
pub(super) fn graph_work_due(
    checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
    now: provenant_core::WallTime,
) -> bool {
    checkpoint.pending_steers.has_pending()
        || (!checkpoint.cancelled && checkpoint.wake_at.is_some_and(|deadline| now >= deadline))
}

pub(super) fn graph_wake_due(
    checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
    now: provenant_core::WallTime,
) -> bool {
    if graph_work_due(checkpoint, now) {
        return true;
    }
    if checkpoint.cancelled {
        checkpoint.nodes.iter().any(|node| {
            matches!(
                node.state,
                provenant_fabric_runtime::graph::NodeState::Pending
                    | provenant_fabric_runtime::graph::NodeState::Running
            )
        })
    } else {
        checkpoint.wake_at.is_none_or(|deadline| now >= deadline)
            || checkpoint.nodes.iter().any(|node| {
                use provenant_fabric_runtime::graph::NodeState;
                node.state == NodeState::Running
                    && !node.attempts.is_empty()
                    && node
                        .launch_retry
                        .as_ref()
                        .and_then(|retry| retry.wake_at)
                        .is_none()
            })
    }
}

/// The wait a visit that found the graph not due earns: until its next timer,
/// while the cursor still caps it at one subject rest. A cancelled graph with
/// nothing left to settle waits for its record to change.
fn not_due_visit(
    checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
    now: provenant_core::WallTime,
) -> crate::tick::Visit {
    if checkpoint.cancelled {
        return crate::tick::Visit::Stuck;
    }
    match checkpoint.wake_at {
        Some(wake_at) if wake_at > now => crate::tick::Visit::StuckUntil(wake_at),
        _ => crate::tick::Visit::Nothing,
    }
}
impl Factory {
    /// Read a project-local graph document through the confined, bounded helpers.
    pub(crate) fn read_graph_document(
        &self,
        path: &Path,
    ) -> Result<provenant_fabric_runtime::graph::GraphDocument, FacadeError> {
        Ok(self.read_graph_document_bytes(path)?.0)
    }

    pub(crate) fn read_graph_document_bytes(
        &self,
        path: &Path,
    ) -> Result<
        (
            provenant_fabric_runtime::graph::GraphDocument,
            PathBuf,
            Vec<u8>,
        ),
        FacadeError,
    > {
        let path = provenant_os::fs::canonicalize(path)
            .map_err(|_| FacadeError::io("read project-local graph document; a bare name is read only from .provenant/scratch/graphs, so pass the explicit path of a legacy .agent-run/graphs document"))?;
        let limit =
            provenant_fabric_runtime::config::GraphLimits::document_bytes_bound().maximum_u64();
        let bytes = if !path.starts_with(&self.cwd) {
            // A submission from a subdirectory is materialised in the enclosing
            // checkout's scratch. Only that graph directory may sit outside cwd.
            let graphs = self
                .graph_documents_directory()
                .map_err(|_| FacadeError::ConfinementRefused { resource: None })?;
            let directory = graphs
                .current_path()
                .map_err(|_| FacadeError::ConfinementRefused { resource: None })?;
            if path.parent() != Some(directory.as_path()) {
                return Err(FacadeError::ConfinementRefused { resource: None });
            }
            let name = path
                .file_name()
                .ok_or(FacadeError::ConfinementRefused { resource: None })?;
            // Keep the verified directory handle through the read: replacing a
            // scratch component after validation must not redirect this access.
            graphs.read_bounded(name, limit)
        } else {
            provenant_os::fs::FileHandle::open_source(&path)
                .and_then(|mut file| file.read_bounded(limit))
        }
        .map_err(|error| match error {
            provenant_os::fs::FsError::TooLarge { .. } => {
                FacadeError::invalid(InvalidInputDetail::GraphDocumentTooLarge)
            }
            _ => FacadeError::io("access graph journal"),
        })?;
        let document = decode_graph_document(&bytes)?;
        Ok((document, path, bytes))
    }

    /// The one selector resolver for graph status, cancel and resume: a graph
    /// ID, a project-local document path or a document SHA-256 hash (prefix)
    /// becomes the graph ID and its document or the retained read error.
    /// Status and cancel can use the identity of an unreadable graph; resume
    /// must propagate its read error rather than treat it as an absent document.
    pub(crate) fn resolve_graph(
        &self,
        selector: &str,
    ) -> Result<
        (
            String,
            Result<
                provenant_fabric_runtime::graph::GraphDocument,
                provenant_fabric_runtime::graph::JournalError,
            >,
        ),
        FacadeError,
    > {
        use provenant_fabric_runtime::graph::FileJournal;
        let refused = || FacadeError::DispatchRefused {
            fact: None,
            disk: None,
            reason: graph_selector_forms(),
        };
        // An exact graph ID wins over every other form, but a hex ID that is
        // also a hash prefix of a document declaring another graph is ambiguous.
        let hash = selector.strip_prefix("sha256:").unwrap_or(selector);
        let hex = !hash.is_empty() && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
        match FileJournal::execution(
            &self.context.roots.state,
            self.context.identity.project,
            selector,
        ) {
            Ok(Some(execution)) => {
                if hex
                    && let Ok(found) = self.documents_by_hash(hash)
                    && found.iter().any(|document| document.graph_id != selector)
                {
                    return Err(refused());
                }
                return Ok((selector.to_owned(), Ok(execution.document)));
            }
            Err(error) if error.is_unreadable() => return Ok((selector.to_owned(), Err(error))),
            _ => {}
        }
        // Paths and hashes select a retained graph just like its exact ID.
        // Resume must use its sealed execution, not re-plan the source file:
        // initial admission may have added compiled template metadata.
        let selected_document = |document: provenant_fabric_runtime::graph::GraphDocument| {
            let id = document.graph_id.clone();
            let document = FileJournal::execution(
                &self.context.roots.state,
                self.context.identity.project,
                &id,
            )
            .map(|execution| execution.map_or(document, |execution| execution.document));
            Ok((id, document))
        };
        // Then a document path: any path-shaped selector, or a bare name of an
        // existing file in the working directory or the scratch graphs directory.
        let path = Path::new(selector);
        let checkout = self.graph_checkout().map_err(|_| refused())?;
        let scratch = checkout.join(".provenant/scratch/graphs").join(path);
        let local = self.cwd.join(path);
        if path.is_absolute()
            || selector.contains(['/', '\\'])
            || selector.ends_with(".json")
            || local.is_file()
            || scratch.is_file()
        {
            let path = if path.components().count() == 1 && !local.exists() {
                scratch
            } else {
                local
            };
            return match self.read_graph_document(&path) {
                Ok(document) => selected_document(document),
                Err(FacadeError::Io { .. }) => Err(refused()),
                Err(error) => Err(error),
            };
        }
        // An unknown ID, or a hash with no match, is not found; an ambiguous
        // prefix or an unsafe graphs directory is refused.
        if !hex {
            return Err(FacadeError::NotFound);
        }
        let Ok(found) = self.documents_by_hash(hash) else {
            return Err(refused());
        };
        match <[_; 1]>::try_from(found) {
            Ok([document]) => selected_document(document),
            Err(found) if found.is_empty() => Err(FacadeError::NotFound),
            Err(_) => Err(refused()),
        }
    }

    /// The scratch graph documents whose SHA-256 starts with `hash`. Symlinked
    /// and non-regular entries fail the no-follow bounded read; an unsafe
    /// graphs directory is an error.
    pub(crate) fn documents_by_hash(
        &self,
        hash: &str,
    ) -> Result<Vec<provenant_fabric_runtime::graph::GraphDocument>, provenant_os::fs::FsError>
    {
        let graphs = self.graph_documents_directory()?;
        let prefix = hash.to_ascii_lowercase();
        let mut found = Vec::new();
        for name in graphs.entries()?.flatten() {
            if let Ok(bytes) = graphs.read_bounded(
                &name,
                provenant_fabric_runtime::config::GraphLimits::document_bytes_bound().maximum_u64(),
            ) && provenant_records::CanonicalV1::file_digest(&bytes)
                .to_string()
                .strip_prefix("sha256:")
                .is_some_and(|digest| digest.starts_with(&prefix))
                && let Ok(document) = decode_graph_document(&bytes)
            {
                found.push(document);
            }
        }
        Ok(found)
    }

    pub(crate) fn graph(
        &self,
        input: GraphInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<provenant_fabric_runtime::graph::GraphRun, FacadeError> {
        self.graph_with_scratch(input, budget, cancel, None, None, None)
    }

    pub(crate) fn graph_with_scratch(
        &self,
        input: GraphInput,
        budget: WaitBudget,
        cancel: &CancelToken,
        prepared_scratch: Option<&Path>,
        admission_timeout: Option<WaitBudget>,
        announce: Option<Announce<'_>>,
    ) -> Result<provenant_fabric_runtime::graph::GraphRun, FacadeError> {
        self.graph_launch_result(
            input,
            budget,
            cancel,
            prepared_scratch,
            admission_timeout,
            announce,
            None,
            None,
            None,
        )
    }

    pub(crate) fn graph_retry(
        &self,
        input: GraphInput,
        budget: WaitBudget,
        cancel: &CancelToken,
        target: &mut super::unified::GraphTarget,
        request: &Value,
    ) -> Result<provenant_fabric_runtime::graph::GraphRun, FacadeError> {
        self.graph_launch_result(
            input,
            budget,
            cancel,
            None,
            None,
            None,
            None,
            Some((target, request)),
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "submission replay disposition and queue launch custody are separate from advancement"
    )]
    pub(super) fn graph_launch_result(
        &self,
        input: GraphInput,
        budget: WaitBudget,
        cancel: &CancelToken,
        prepared_scratch: Option<&Path>,
        admission_timeout: Option<WaitBudget>,
        announce: Option<Announce<'_>>,
        replayed: Option<&mut bool>,
        retry: Option<(&mut super::unified::GraphTarget, &Value)>,
        queue_launch: Option<&super::queue_registry::AuthorisedQueueLaunch>,
    ) -> Result<provenant_fabric_runtime::graph::GraphRun, FacadeError> {
        let facts = provenant_confinement::worktrees::RepoFacts::default();
        use provenant_fabric_runtime::coordination::input::ValidateInput;
        use provenant_fabric_runtime::graph::{FileJournal, GraphJournal};
        let input = match input {
            GraphInput::Status { extra, id } => GraphInput::Status {
                extra,
                id: self.resolve_graph(&id)?.0,
            },
            GraphInput::Cancel { extra, id, reason } => GraphInput::Cancel {
                extra,
                id: self.resolve_graph(&id)?.0,
                reason,
            },
            input => input,
        };
        input
            .validate_input(provenant_core::WaitTransport::Cli)
            .map_err(|error| {
                FacadeError::from(
                    &provenant_fabric_runtime::coordination::CoordinationError::Input(error),
                )
            })?;
        let resume = matches!(&input, GraphInput::Resume { .. });
        // The one context for this graph launch, resolved by the owner when a
        // delivery check first needs it.
        // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
        let ports = provenant_config::PortTable::read_for(
            Some(self.cwd.as_path()),
            self.context.roots.state.as_path(),
        )
        .map_err(|error| FacadeError::io(error.to_string()))?;
        let forge =
            provenant_run::ForgeOnce::new(self.context.roots.state.as_path(), &self.cwd, &ports);
        let mut scratch_source = None;
        let mut submission_refusals = Vec::new();
        let document = match &input {
            GraphInput::Run { document, .. } | GraphInput::Resume { document, .. } => {
                let scratch = match prepared_scratch {
                    Some(scratch) => scratch.to_path_buf(),
                    None => self
                        .prepare_scratch(cancel)
                        .map_err(scratch_prepare_error)?,
                };
                let mut document = if resume {
                    self.resolve_graph(&document.to_string_lossy())?
                        .1
                        .map_err(graph_journal_error)?
                } else {
                    let path = if document.is_absolute() {
                        document.clone()
                    } else if document.components().count() == 1
                        && !self.cwd.join(document).exists()
                    {
                        scratch.join("graphs").join(document)
                    } else {
                        self.cwd.join(document)
                    };
                    let (document, source, bytes) = self.read_graph_document_bytes(&path)?;
                    if let Ok(graphs) = provenant_os::fs::canonicalize(&scratch.join("graphs"))
                        && source.parent() == Some(graphs.as_path())
                        && let Some(name) = source.file_name()
                    {
                        scratch_source = Some((graphs, name.to_owned(), bytes));
                    }
                    document
                };
                if let Some(branch) = &document.integration_branch {
                    provenant_run::HostDeliveryContext::validate_integration_target(
                        &self.cwd,
                        branch,
                        forge.get().map_err(run_error)?,
                    )
                    .map_err(run_error)?;
                }
                if retry.is_none() {
                    let checkpoint = FileJournal::read_checkpoint(
                        &self.context.roots.state,
                        self.context.identity.project,
                        &document.graph_id,
                    )
                    .map_err(graph_journal_error)?;
                    let admitted = checkpoint.is_some();
                    // Preflight checks topology only. Capture and admit the requester
                    // PATH after the journal-locked submission replay decision below.
                    let extensions = match &input {
                        GraphInput::Resume { extend, .. } => extend.as_slice(),
                        _ => &[],
                    };
                    let candidate = match checkpoint.as_ref() {
                        Some(checkpoint) => {
                            provenant_fabric_runtime::graph::admit_running_candidate(
                                &document,
                                checkpoint,
                                extensions,
                                &self.context.config.graph.limits,
                                &self.context.config.graph.budget,
                                None,
                            )
                        }
                        None => {
                            provenant_fabric_runtime::graph::admit_candidate_with_review_policy(
                                &document,
                                None,
                                extensions,
                                &self.context.config.graph.limits,
                                &self.context.config.graph.budget,
                                None,
                                &self.context.review_policy,
                            )
                        }
                    }
                    .map_err(FacadeError::graph_candidate)?;
                    let expanded = candidate.expanded();
                    if !admitted && !resume {
                        validate_new_submission(self, &document, expanded, &facts)?;
                        // No node has launched yet: a dirty-worktree refusal here
                        // costs no plan-node tokens. WIP and continue modes record
                        // their outcome on the node before any launch.
                        // Resolve a holder to its CLI-addressable work key from
                        // the run store. An unreadable or absent record leaves
                        // the key unresolved; the shared formatter then advises
                        // the bare sweep and still names the attempt.
                        let resolve_holder =
                            |holder: provenant_core::AttemptId| -> Option<provenant_records::WorkKey> {
                                let context = provenant_run::ExecutionContext {
                                    state_root: self.context.roots.state.clone(),
                                    project_id: self.context.identity.project,
                                    actor_id: self.context.identity.inbox.actor,
                                    read_prompts: false,
                                };
                                let cancel = CancelToken::new();
                                let call = provenant_run::Request {
                                    clock: &self.clock,
                                    cancel: &cancel,
                                };
                                let store =
                                    provenant_run::RunStore::open_read_only(&context, &call).ok()??;
                                store.work_key(holder, &call).ok()
                            };
                        submission_refusals = preflight_writer_worktrees(
                            self,
                            &facts,
                            &mut document,
                            expanded,
                            &resolve_holder,
                        )?;
                    }
                    if !resume && document.submission_patch.is_none() {
                        let submission_key = document
                            .provenance
                            .as_ref()
                            .and_then(|provenance| {
                                provenance
                                    .operation_id
                                    .as_ref()
                                    .map(|id| id.as_str().to_owned())
                            })
                            .unwrap_or_else(|| format!("submit:{}", document.graph_id));
                        provenant_fabric_runtime::graph::patch::submission(
                            &mut document,
                            &submission_key,
                            &self.context.config.graph.limits,
                            self.context.port_table.worktree_layout.clone(),
                        )
                        .map_err(super::interface::graph_patch_error)?;
                    }
                    // A new writer does not exist until the kernel has journalled
                    // its provisioning intent. Check a declared branch or an
                    // existing checkout here; provisioning still verifies the
                    // actual checkout at launch, and a host-planned writer has
                    // no branch yet to compare with the integration target.
                    validate_delivery_targets(self, expanded, &facts, admitted)?;
                }
                Some(document)
            }
            _ => None,
        };
        let id = match &input {
            GraphInput::Status { id, .. } | GraphInput::Cancel { id, .. } => id.as_str(),
            _ => document
                .as_ref()
                .ok_or_else(|| FacadeError::field("document"))?
                .graph_id
                .as_str(),
        };
        // An unreadable record has no trustworthy node or attempt state.
        let unreadable_snapshot = |message: String| {
            use provenant_fabric_runtime::graph::{GraphCheckpoint, GraphRun, GraphStatus};
            GraphRun {
                status: GraphStatus::Paused,
                outcome: None,
                checkpoint: GraphCheckpoint {
                    cancellation_request_receipt: None,
                    pending_writer_provisioning: Default::default(),
                    pending_steers: Default::default(),

                    bases: None,
                    subject: None,
                    extra: Default::default(),
                    delivery_queue_controls: None,
                    delivery_ci_superseded: Vec::new(),
                    expansions: Vec::new(),
                    remaining: None,
                    instance_id: None,
                    delivery_required: false,
                    delivered: false,
                    pull_request: None,
                    integration_pin: None,
                    cancelled: false,
                    on_stop_defaults: provenant_records::OnStop::default(),
                    review_policy: None,
                    cancel_reason: None,
                    pause: None,
                    unknown_usage: Vec::new(),
                    unknown_usage_omitted: 0,
                    usage_events: Vec::new(),
                    usage_events_omitted: 0,
                    settlements: 0,
                    extensions: Vec::new(),
                    asks: Vec::new(),
                    ask_actor: None,
                    wake_at: None,
                    pause_asks: 0,
                    limit_notes: Vec::new(),
                    schema_version: 2,
                    graph_id: id.to_owned(),
                    plan_digest: String::new(),
                    nodes: Vec::new(),
                },
                advance_note: Some(message),
            }
        };
        if matches!(input, GraphInput::Status { .. }) {
            let mut checkpoint = match FileJournal::read_status_checkpoint(
                &self.context.roots.state,
                self.context.identity.project,
                id,
            ) {
                Ok(checkpoint) => checkpoint.ok_or(FacadeError::NotFound)?,
                Err(error) if error.is_unreadable() => {
                    return Ok(unreadable_snapshot(
                        provenant_fabric_runtime::graph::unreadable_graph_explanation(id, &error),
                    ));
                }
                Err(error) => return Err(graph_journal_error(error)),
            };
            if let (Ok(boot), Ok(now)) = (
                self.clock.boot_identity(),
                self.clock.host_monotonic_micros(),
            ) {
                graph_status_elapsed(&mut checkpoint, &boot, now);
            }
            let mut run = graph_snapshot(checkpoint);
            let sidecar_error = FileJournal::read_advance_note(
                &self.context.roots.state,
                self.context.identity.project,
                id,
            )
            .map_err(|_| FacadeError::io("access graph journal"))?;
            run.advance_note = sidecar_error.or(run.advance_note);
            return Ok(run);
        }
        if matches!(input, GraphInput::Cancel { .. })
            && FileJournal::retire_unreadable(
                &self.context.roots.state,
                self.context.identity.project,
                id,
                budget,
                cancel,
                &self.clock,
                |checkpoint| {
                    let Some(checkpoint) = checkpoint else {
                        return Ok(());
                    };
                    let mut first_error = None;
                    let mut owner = BinaryRunOwner {
                        factory: self,
                        allow_remote: true,
                        actor: None,
                        chair: None,
                    };
                    for attempt in checkpoint.nodes.iter().flat_map(|node| &node.attempts) {
                        if (attempt.state
                            != provenant_fabric_runtime::graph::AttemptState::Terminal
                            || self.remote_graph_attempt(attempt))
                            && let Err(error) =
                                self.cancel_graph_attempt(&mut owner, attempt, budget, cancel)
                        {
                            first_error.get_or_insert(error);
                        }
                    }
                    if let Some(actor) = &checkpoint.ask_actor {
                        for ask in &checkpoint.asks {
                            let scope = provenant_fabric_runtime::graph::AskScope { actor, ask };
                            if let Err(error) =
                                graph_ask_with(self, cancel, actor, &ask.ask_id, |service| {
                                    graph_ask_close(service, &scope, cancel)
                                })
                            {
                                first_error.get_or_insert(error);
                            }
                        }
                    } else if !checkpoint.asks.is_empty() {
                        first_error.get_or_insert(FacadeError::StateCorrupt);
                    }
                    if let Some(error) = first_error {
                        return Err(Box::new(error));
                    }
                    Ok(())
                },
            )
            .map_err(|error| FacadeError::DispatchRefused {
                reason: format!("cancel graph {id}: {error}"),
                fact: None,
                disk: None,
            })?
        {
            return Ok(unreadable_snapshot(
                "Unreadable graph record retired. Identifiable attempts and inbox requests were cancelled; unidentifiable work and writer fences require inspection.".into(),
            ));
        }
        let cancel_request = match &input {
            GraphInput::Cancel { reason, .. } => Some(
                FileJournal::request_cancellation(
                    &self.context.roots.state,
                    self.context.identity.project,
                    provenant_fabric_runtime::graph::CancellationTarget {
                        graph_id: id,
                        node: None,
                        reason: reason.as_deref(),
                    },
                    budget,
                    cancel,
                    &self.clock,
                )
                .map_err(graph_journal_error)?,
            ),
            _ => None,
        };
        let open = |budget| {
            FileJournal::open(
                &self.context.roots.state,
                self.context.identity.project,
                id,
                budget,
                cancel,
                &self.clock,
            )
        };
        let launch_digest = document
            .as_ref()
            .and_then(|document| document.replay_digest());
        let mut journal = if let Some(request_id) = cancel_request.as_ref() {
            match FileJournal::try_open(
                &self.context.roots.state,
                self.context.identity.project,
                id,
            ) {
                Ok(journal) => journal,
                Err(error) if error.is_lock_timeout() => {
                    let checkpoint = FileJournal::read_checkpoint(
                        &self.context.roots.state,
                        self.context.identity.project,
                        id,
                    )
                    .map_err(graph_journal_error)?
                    .ok_or(FacadeError::NotFound)?;
                    return Ok(cancellation_receipt(
                        graph_snapshot(checkpoint),
                        request_id.clone(),
                    ));
                }
                Err(error) => return Err(graph_journal_error(error)),
            }
        } else {
            match launch_digest {
                // A fresh launch does not queue behind another launch that bound
                // this name to other input: it loses the name at once and takes
                // the next one. While the holder has not bound yet, probe in short
                // slices so the answer arrives as soon as it binds. The same input
                // waits, as a replay.
                Some(digest) => loop {
                    let slice = WaitBudget::up_to(
                        self.clock.mono_now(),
                        provenant_core::DurationMicros::from_micros(200_000),
                    )
                    .cap_at(budget.deadline().as_mono_time());
                    match open(slice) {
                        Err(error)
                            if error.is_lock_timeout()
                                && budget.remaining(self.clock.mono_now()).as_micros() > 0 =>
                        {
                            let bound = FileJournal::execution(
                                &self.context.roots.state,
                                self.context.identity.project,
                                id,
                            )
                            .ok()
                            .flatten();
                            match bound {
                                Some(bound) if bound.document.replay_digest() != Some(digest) => {
                                    return Err(FacadeError::Conflict);
                                }
                                Some(_) => break open(budget),
                                None => continue,
                            }
                        }
                        opened => break opened,
                    }
                },
                None => open(budget),
            }
            .map_err(|_| FacadeError::io("access graph journal"))?
        };
        if let Some(document) = &document {
            let mut checkpoint = journal.load(id).map_err(graph_journal_error)?;
            if let Some(authorised) = queue_launch {
                if authorised.item.graph_id.as_str() != id {
                    return Err(FacadeError::Conflict);
                }
                let execution_directory = self.cwd.to_string_lossy();
                let registry =
                    super::queue_registry::QueueRegistry::open(self.context.roots.state.as_path())
                        .map_err(|_| FacadeError::Conflict)?;
                registry
                    .revalidate_launch(
                        authorised,
                        &self.context.identity.project.to_string(),
                        execution_directory.as_ref(),
                        checkpoint.is_some(),
                        budget,
                        cancel,
                        &self.clock,
                    )
                    .map_err(|_| FacadeError::Conflict)?;
            }
            // GC and admission hold this graph's lock. If collection removed
            // the source after it was read, restore the exact bytes before
            // publishing a new pending checkpoint or launching a node.
            if let Some((directory, name, bytes)) = &scratch_source {
                restore_scratch_source(directory, name, bytes)?;
            }
            let existing = checkpoint.is_some();
            let bound_execution = if existing {
                Some(
                    FileJournal::execution(
                        &self.context.roots.state,
                        self.context.identity.project,
                        id,
                    )
                    .map_err(graph_journal_error)?
                    .ok_or(FacadeError::StateCorrupt)?,
                )
            } else {
                None
            };
            // Retry the bound execution, with the reset staged under this lock.
            let is_retry = retry.is_some();
            let document = if is_retry {
                bound_execution
                    .as_ref()
                    .map(|bound| &bound.document)
                    .ok_or(FacadeError::NotFound)?
            } else {
                document
            };
            if resume
                && bound_execution
                    .as_ref()
                    .is_some_and(|bound| bound.document.queue.is_some())
            {
                let pending_control = checkpoint
                    .as_ref()
                    .map(super::queue_controls::checkpoint_has_pending_control)
                    .transpose()?
                    .unwrap_or(false);
                if pending_control
                    && !retry.as_ref().is_some_and(|(_, request)| {
                        request.get("queue_control").is_some()
                            || request.get("queue_accept_retry").is_some()
                    })
                {
                    return Err(FacadeError::Busy);
                }
                if !super::queue_controls::reserve_control_capacity(self, id, budget, cancel)? {
                    return Err(FacadeError::Busy);
                }
            }
            let extensions = match &input {
                GraphInput::Resume { extend, .. } => extend.as_slice(),
                _ => &[],
            };
            // A graph name holds one launch input. A new launch that finds the
            // name bound to another digest lost a race for it; never resume or
            // patch the other launch's graph.
            if let (Some(bound), Some(digest)) = (&bound_execution, document.replay_digest()) {
                if bound.document.replay_digest() != Some(digest) {
                    return Err(FacadeError::Conflict);
                }
                if let Some(replayed) = replayed {
                    // The journal lock, not the optimistic name lookup, decides
                    // who created this submission. A matching waiter only reads.
                    *replayed = true;
                    let mut run = graph_snapshot(checkpoint.ok_or(FacadeError::StateCorrupt)?);
                    run.advance_note = FileJournal::read_advance_note(
                        &self.context.roots.state,
                        self.context.identity.project,
                        id,
                    )
                    .map_err(graph_journal_error)?
                    .or(run.advance_note);
                    return Ok(run);
                }
            }
            // Capture before retry validation or staged resets, including no-op
            // retries of settled graphs. Failure must preserve the bound execution.
            let requester_path = self.requester_lane_path()?;
            let mut retry_changed = false;
            if let Some((target, request)) = retry {
                let brief_given = request.get("brief").is_some_and(|v| !v.is_null());
                self.prepare_retry_with_journal(
                    target,
                    request,
                    document,
                    checkpoint.as_mut().ok_or(FacadeError::NotFound)?,
                    &mut journal,
                )?;
                // Read the target after preparation: a settled one-node graph
                // infers its node there, and that retry must be staged as a
                // changed candidate rather than admitted as a running no-op.
                let node_given = target.node.is_some();
                retry_changed = brief_given || node_given || !extensions.is_empty();
            }
            let candidate = match checkpoint.as_ref().filter(|_| !retry_changed) {
                Some(checkpoint) => provenant_fabric_runtime::graph::admit_running_candidate(
                    document,
                    checkpoint,
                    extensions,
                    &self.context.config.graph.limits,
                    &self.context.config.graph.budget,
                    Some(&requester_path),
                ),
                None => provenant_fabric_runtime::graph::admit_candidate_with_review_policy(
                    document,
                    checkpoint.as_ref(),
                    extensions,
                    &self.context.config.graph.limits,
                    &self.context.config.graph.budget,
                    Some(&requester_path),
                    &self.context.review_policy,
                ),
            }
            .map_err(FacadeError::graph_candidate)?;
            let mut ledger_warning = None;
            let integration_base = if existing {
                checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.bases)
                    .and_then(|bases| bases.integration)
            } else if let Some(branch) = &document.integration_branch {
                let remote = &forge.get().map_err(run_error)?.remote.value;
                let reference = match branch.strip_prefix(&format!("{remote}/")) {
                    Some(branch) => format!("refs/remotes/{remote}/{branch}"),
                    None => format!("refs/heads/{branch}"),
                };
                let git = provenant_os::git::git_executable()
                    .ok_or_else(|| FacadeError::io("locate git"))?;
                // A missing local integration branch starts where the batch is
                // measured from, rather than refusing the graph.
                // The shared ref ledger records whether this graph made the
                // branch or found it, so cleanup never claims a human's ref.
                if !branch.starts_with(&format!("{remote}/")) {
                    let start = document
                        .review_base
                        .as_deref()
                        .filter(|base| !base.is_empty());
                    match provenant_confinement::worktrees::RefLedger::open(
                        self.context.roots.state.as_path(),
                        self.context.identity.project,
                    ) {
                        Ok(ledger) => {
                            (_, ledger_warning) = provenant_run::ensure_recorded_local_branch(
                                &git,
                                &self.cwd,
                                branch,
                                start,
                                &ledger,
                                &provenant_run::Request {
                                    clock: &self.clock,
                                    cancel,
                                },
                            )
                            .map_err(run_error)?;
                        }
                        Err(error) => {
                            provenant_run::ensure_local_branch(&git, &self.cwd, branch, start)
                                .map_err(run_error)?;
                            ledger_warning = Some(format!(
                                "could not record ownership of {branch}: {error}; it is retained as unobserved"
                            ));
                        }
                    }
                }
                Some(self.resolve_base(&self.cwd, &reference, &facts, cancel)?)
            } else {
                None
            };
            let review_base = if existing {
                checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.bases)
                    .and_then(|bases| bases.review)
            } else if let Some(reference) = document
                .review_base
                .as_deref()
                .filter(|base| !base.is_empty())
            {
                Some(self.resolve_base(&self.cwd, reference, &facts, cancel)?)
            } else {
                None
            };
            journal
                .bind(provenant_fabric_runtime::graph::GraphExecution {
                    peer_origin_context: None,
                    peer_submission_digest: None,
                    requester_path: Some(requester_path.clone()),
                    extra: Default::default(),
                    bases: GraphBaseBinding::new(review_base, integration_base),
                    directory: self.cwd.clone(),
                    document: document.clone(),
                })
                .map_err(|error| match error {
                    error if error.code() == "too_large" => graph_journal_error(error),
                    _ => FacadeError::Conflict,
                })?;
            // Manual replay must use the same host directory as the original
            // execution, just as background advancement does.
            let rebound = if let Some(execution) = bound_execution.as_ref()
                && execution.directory != self.cwd
            {
                Some(self.for_graph_directory(&execution.directory)?)
            } else {
                None
            };
            if is_retry {
                journal
                    .set_requester_path(requester_path.clone())
                    .map_err(graph_journal_error)?;
                journal
                    .save(checkpoint.as_ref().ok_or(FacadeError::NotFound)?)
                    .map_err(graph_journal_error)?;
            }
            let mut owner = BoundGraphOwner {
                writer_launch_budget: None,
                admission_timeout,
                launch_warnings: ledger_warning
                    .into_iter()
                    .map(|message| {
                        let code = provenant_records::warning::REF_OWNERSHIP_UNRECORDED;
                        provenant_records::Warning::new(
                            code,
                            message,
                            provenant_records::warning::detected_source(code),
                        )
                    })
                    .collect(),
                repo_facts: facts.clone(),
                factory: rebound.as_ref().unwrap_or(self),
                integration_base: GraphBaseBinding::new(review_base, integration_base),
                integration_branch: document.integration_branch.clone(),
                network: graph_network(document),
                capability_overrides: graph_capability_overrides(document),
                exclude: graph_exclude(document),
                budget,
                cancel,
                prices: None,
                tick: false,
            };
            for (node, path, refusal) in &submission_refusals {
                owner.retain_submission_refusal(&document.graph_id, node, path, refusal)?;
            }
            let graph_config = &owner.factory.context.config.graph;
            let mut journal = AnnouncingJournal {
                journal: &mut journal,
                document,
                announce,
            };
            let run = if resume {
                let extensions = match &input {
                    GraphInput::Resume { extend, .. } => extend.as_slice(),
                    _ => &[],
                };
                if is_retry {
                    provenant_fabric_runtime::graph::resume_admitted(
                        document,
                        &mut owner,
                        &mut journal,
                        &graph_config.limits,
                        &graph_config.budget,
                        extensions,
                        candidate,
                    )
                } else {
                    provenant_fabric_runtime::graph::resume_with_budget(
                        document,
                        &mut owner,
                        &mut journal,
                        &graph_config.limits,
                        &graph_config.budget,
                        extensions,
                    )
                }
            } else {
                let refusals: Vec<_> = submission_refusals
                    .iter()
                    .map(|(node, _, refusal)| (node.clone(), refusal.reason.clone()))
                    .collect();
                provenant_fabric_runtime::graph::advance_with_submission_refusals(
                    document,
                    &mut owner,
                    &mut journal,
                    &graph_config.limits,
                    &graph_config.budget,
                    &refusals,
                )
            };
            let run = run.map_err(|error| match error {
                provenant_fabric_runtime::graph::GraphError::Run(error) => error,
                provenant_fabric_runtime::graph::GraphError::Invalid(reason) => {
                    FacadeError::invalid(InvalidInputDetail::graph_reason(reason))
                }
                provenant_fabric_runtime::graph::GraphError::Admission(reason) => match reason {
                    provenant_fabric_runtime::graph::AdmissionError::Schema(_) => {
                        FacadeError::invalid(provenant_fabric_runtime::coordination::facade::InvalidInputDetail::Schema)
                    }
                    _ => FacadeError::field("document"),
                },
                provenant_fabric_runtime::graph::GraphError::Candidate(error) => FacadeError::graph_candidate(error),
                provenant_fabric_runtime::graph::GraphError::Refused(reason) => {
                    FacadeError::DispatchRefused {
                        reason,
                        disk: None,
                        fact: None,
                    }
                }
                provenant_fabric_runtime::graph::GraphError::PlanChanged => FacadeError::Conflict,
                provenant_fabric_runtime::graph::GraphError::Journal(error) => {
                    graph_journal_error(error)
                }
                _ => FacadeError::StateCorrupt,
            })?;
            // A manual advance that succeeded supersedes an earlier failure.
            FileJournal::set_advance_note(
                &self.context.roots.state,
                self.context.identity.project,
                id,
                None,
            )
            .map_err(|_| FacadeError::io("access graph journal"))?;
            return Ok(run);
        }
        let mut checkpoint = journal
            .load(id)
            .map_err(graph_journal_error)?
            .ok_or(FacadeError::NotFound)?;
        if let GraphInput::Cancel { reason, .. } = &input {
            let execution = FileJournal::execution(
                &self.context.roots.state,
                self.context.identity.project,
                id,
            )
            .map_err(graph_journal_error)?
            .ok_or(FacadeError::NotFound)?;
            journal
                .apply_cancellation(&execution.document, &mut checkpoint)
                .map_err(graph_journal_error)?;
            // Persist the admission fence before asking the run owner to stop live attempts.
            if !checkpoint.cancelled || reason.is_some() {
                checkpoint.cancel_reason = reason.clone();
            }
            checkpoint.cancelled = true;
            let detached = provenant_fabric_runtime::graph::relay::fence_detached_cancellation(
                &execution.document,
                &mut checkpoint,
            )
            .map_err(|_| FacadeError::field("id"))?;
            provenant_fabric_runtime::graph::mark_cancelled_nodes_without_live_attempts(
                &mut checkpoint,
            );
            journal.save(&checkpoint).map_err(graph_journal_error)?;
            let mut owner = BinaryRunOwner {
                factory: self,
                allow_remote: true,
                actor: None,
                chair: None,
            };
            // One unresolvable target must not strand the others; report the first failure last.
            let mut first_error = None;
            for node in &checkpoint.nodes {
                if detached.contains(&node.id) {
                    continue;
                }
                for attempt in &node.attempts {
                    if attempt.state == provenant_fabric_runtime::graph::AttemptState::Terminal
                        && !self.remote_graph_attempt(attempt)
                    {
                        continue;
                    }
                    if let Err(error) =
                        self.cancel_graph_attempt(&mut owner, attempt, budget, cancel)
                    {
                        first_error.get_or_insert(error);
                    }
                }
            }
            let mut graph_owner = BoundGraphOwner {
                writer_launch_budget: None,
                admission_timeout: None,
                launch_warnings: Vec::new(),
                repo_facts: facts.clone(),
                factory: self,
                integration_base: None,
                integration_branch: None,
                network: None,
                capability_overrides: Default::default(),
                exclude: Vec::new(),
                budget,
                cancel,
                prices: None,
                tick: false,
            };
            if provenant_fabric_runtime::graph::settle_cancelled_nodes(
                &mut checkpoint,
                &mut graph_owner,
                &mut journal,
            )
            .is_err()
            {
                first_error.get_or_insert_with(|| FacadeError::io("settle cancelled graph nodes"));
            }
            if provenant_fabric_runtime::graph::close_resolved_asks(
                &mut checkpoint,
                &mut graph_owner,
                &mut journal,
            )
            .is_err()
            {
                first_error.get_or_insert_with(|| FacadeError::io("close cancelled graph asks"));
            }
            if let Some(error) = first_error {
                return Err(error);
            }
        }
        let run = graph_snapshot(checkpoint);
        Ok(match cancel_request {
            Some(request_id) => cancellation_receipt(run, request_id),
            None => run,
        })
    }

    pub(crate) fn graph_checkout(&self) -> Result<PathBuf, provenant_os::fs::FsError> {
        provenant_os::git::repository_path(&self.cwd, provenant_os::git::RepositoryPath::Toplevel)
            .map_err(|source| provenant_os::fs::FsError::Io {
                operation: "locate graph checkout",
                path: self.cwd.clone(),
                source,
            })
    }

    fn graph_documents_directory(
        &self,
    ) -> Result<provenant_os::fs::Directory, provenant_os::fs::FsError> {
        [".provenant", "scratch", "graphs"].iter().try_fold(
            provenant_os::fs::Directory::open_anchor(&self.graph_checkout()?)?,
            |directory, name| directory.open_verified_directory(std::ffi::OsStr::new(name)),
        )
    }

    /// Create and exclude project scratch. The exclude lock guards a short
    /// read-modify-write, so it has its own bounded wait: a caller's `--wait`
    /// bounds the result, and may already be spent when parallel launches
    /// queue here (#3232).
    pub(crate) fn prepare_scratch(
        &self,
        cancel: &CancelToken,
    ) -> Result<PathBuf, provenant_confinement::worktrees::WorktreeError> {
        let budget = WaitBudget::cli(self.clock.mono_now(), 30)
            .map_err(|_| provenant_confinement::worktrees::WorktreeError::InvalidRequest)?;
        // Scratch belongs to the selected checkout, even when the command was
        // invoked from one of its subdirectories. Keep self.cwd unchanged for
        // relative launch arguments and the persisted execution directory.
        let checkout = self.graph_checkout()?;
        provenant_confinement::worktrees::with_context(
            &self.context.roots,
            &self.home,
            &checkout,
            &self.clock,
            cancel,
            |context| {
                let repo = context.utility.open_repo(
                    context.executor,
                    &checkout,
                    context.utility_budget,
                    cancel,
                )?;
                provenant_confinement::scratch::ensure_with_budget(
                    &repo,
                    &self.clock,
                    cancel,
                    budget,
                )
            },
        )
    }
}

pub(super) fn graph_selector_forms() -> String {
    "unknown or ambiguous graph selector; accepted forms are a graph ID, a project-local document path, or the document SHA-256 hash".to_owned()
}

impl Factory {
    /// A finished peer attempt may still own attached descendants.
    pub(crate) fn remote_graph_attempt(
        &self,
        attempt: &provenant_fabric_runtime::graph::GraphAttempt,
    ) -> bool {
        attempt.placement_host.is_some()
            && attempt
                .attempt_ref
                .as_deref()
                .and_then(|reference| reference.split_once('/'))
                .is_some_and(|(host, _)| host != self.context.identity.host.to_string())
    }

    /// Address a receiver-owned graph even when its launch reply was lost.
    pub(super) fn cancel_peer_submission(
        &self,
        attempt: &provenant_fabric_runtime::graph::GraphAttempt,
        stop: bool,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<Option<bool>, FacadeError> {
        let host = if let Some(reference) = attempt.attempt_ref.as_deref() {
            Some(
                reference
                    .split_once('/')
                    .ok_or(FacadeError::StateCorrupt)?
                    .0
                    .parse()
                    .map_err(|_| FacadeError::StateCorrupt)?,
            )
        } else if let Some(host) = attempt.placement_host_id {
            Some(host)
        } else if let Some(name) = attempt.placement_host.as_deref() {
            let local = self.context.identity.host;
            Some(
                if matches!(name, "local" | "localhost")
                    || name
                        .parse::<provenant_core::HostId>()
                        .is_ok_and(|host| host == local)
                {
                    local
                } else {
                    match self.context.peer_host(name) {
                        Some(host) => host,
                        // An older checkpoint may retain only a removed alias.
                        // Missing routing is uncertainty, never proof of drainage.
                        None if !stop => return Ok(Some(false)),
                        None => return Err(FacadeError::UnknownHost),
                    }
                },
            )
        } else {
            None
        };
        let Some(host) = host.filter(|host| *host != self.context.identity.host) else {
            return Ok(None);
        };
        let submission = graph_operation("graph-attempt-operation", &attempt.key)?;
        let operation_id = peer::peer_cancel_operation(&submission)?;
        let owner = BinaryRunOwner {
            factory: self,
            allow_remote: true,
            actor: Some(
                attempt
                    .launch_actor
                    .parse()
                    .map_err(|_| FacadeError::StateCorrupt)?,
            ),
            chair: None,
        };
        match owner.peer(
            host,
            PeerAction::CancelSubmission {
                extra: Default::default(),
                graph_context: provenant_fabric_runtime::hosts::GraphCancelContext {
                    launch_actor: attempt
                        .launch_actor
                        .parse()
                        .map_err(|_| FacadeError::StateCorrupt)?,
                },
                submission,
                operation_id,
                stop,
            },
            budget,
            cancel,
        ) {
            Ok(PeerResult::SubmissionCancelled { settled, .. }) => Ok(Some(settled)),
            // Pre-cutover peers admitted direct run attempts without a receiver
            // graph. Only a retained target and definite absence permit using
            // the existing by-reference cancellation and observation contract.
            Err(FacadeError::NotFound) if attempt.attempt_ref.is_some() => Ok(None),
            Err(error) => Err(error),
            Ok(_) => Err(FacadeError::StateCorrupt),
        }
    }

    /// Cancel one live graph attempt. A missing checkpoint reference (a crash
    /// between acceptance and the save) is recovered from the stable operation ID.
    pub(crate) fn cancel_graph_attempt(
        &self,
        owner: &mut BinaryRunOwner<'_>,
        attempt: &provenant_fabric_runtime::graph::GraphAttempt,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<(), FacadeError> {
        if self
            .cancel_peer_submission(attempt, true, budget, cancel)?
            .is_some()
        {
            return Ok(());
        }
        owner.actor = Some(
            attempt
                .launch_actor
                .parse()
                .map_err(|_| FacadeError::StateCorrupt)?,
        );
        let targets = match attempt.attempt_ref.as_deref() {
            Some(reference) => {
                let (host, attempt_id) =
                    reference.split_once('/').ok_or(FacadeError::StateCorrupt)?;
                vec![AttemptTarget {
                    extra: Default::default(),
                    host: Some(host.parse().map_err(|_| FacadeError::StateCorrupt)?),
                    attempt: attempt_id.parse().map_err(|_| FacadeError::StateCorrupt)?,
                }]
            }
            None => {
                let accepted = graph_operation("graph-attempt-operation", &attempt.key)?;
                let store = owner.store(cancel)?;
                let call = owner.call(cancel);
                // An operation this actor never accepted launched nothing to stop.
                match store.operation_attempt(&accepted, &call) {
                    Ok(admitted) => vec![AttemptTarget {
                        extra: Default::default(),
                        host: Some(self.context.identity.host),
                        attempt: admitted,
                    }],
                    Err(provenant_run::RunError::NotFound) => vec![],
                    Err(error) => return Err(run_error(error)),
                }
            }
        };
        let mut first_error = None;
        for target in targets {
            // RunStore arbitrates cancellation against continuation admission
            // under the parent publication fence, then follows the validated
            // successor chain if a child already won admission.
            let operation_id =
                graph_operation(&format!("graph-cancel-{}", target.attempt), &attempt.key)?;
            if let Err(error) = owner.run(
                RunInput::Cancel {
                    extra: Default::default(),
                    target,
                    operation_id,
                },
                budget,
                cancel,
            ) {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
pub(super) fn graph_operation(
    domain: &str,
    key: &provenant_fabric_runtime::graph::AttemptKey,
) -> Result<provenant_core::OperationId, FacadeError> {
    let digest = provenant_records::CanonicalV1::record_digest(domain, 1, key)
        .map_err(|_| FacadeError::field("key"))?;
    provenant_core::OperationId::parse(&format!("graph-{}", provenant_core::hex(digest.as_bytes())))
        .map_err(|_| FacadeError::field("key"))
}

#[cfg(test)]
#[allow(
    dead_code,
    unused_imports,
    reason = "the custom worktree driver includes this module without libtest"
)]
mod tests {
    use super::*;

    #[test]
    fn when_false_node_never_binds_writer() {
        use provenant_fabric_runtime::graph::{AccessMode, GraphNode, WhenTerm};
        let outcomes = std::collections::BTreeMap::from([(
            "lane".to_owned(),
            (Some("abc123".to_owned()), None),
        )]);
        let mut live = GraphNode::default();
        live.access = AccessMode::WorktreeWrite;
        live.worktree = Some("lane".into());
        let mut skipped = GraphNode::default();
        skipped.access = AccessMode::WorktreeWrite;
        skipped.worktree = Some("lane".into());
        skipped.when = vec![WhenTerm {
            name: "write".into(),
            expected: "true".into(),
            actual: "false".into(),
        }];
        let mut nodes = vec![live, skipped];
        apply_writer_outcomes(&mut nodes, &outcomes);
        assert_eq!(nodes[0].wip_commit.as_deref(), Some("abc123"));
        assert!(
            nodes[1].wip_commit.is_none(),
            "a false-`when` node must not be bound eagerly"
        );
        assert!(nodes[1].writer_dirty_warning.is_none());
    }

    #[test]
    fn unreadable_checkpoint_reported_once_then_skipped() {
        use provenant_core::StateRoot;
        use provenant_os::fs::SystemPathResolver;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let inputs = provenant_test_support::root_inputs(&base).unwrap();
        let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
        let project = provenant_core::ProjectId::from_bytes([11; 16]);
        let directory = base.join("state/fabric/graphs").join(project.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("graph-g.json"), b"{} corrupt").unwrap();

        // The first sighting of unreadable bytes is reported once.
        assert!(
            provenant_fabric_runtime::graph::FileJournal::read_checkpoint_for_tick(
                &root, project, "g"
            )
            .is_err()
        );
        // Later ticks over the same bytes skip the quarantined record, and the
        // quarantine marker names the reason.
        assert!(
            provenant_fabric_runtime::graph::FileJournal::read_checkpoint_for_tick(
                &root, project, "g"
            )
            .unwrap()
            .is_none()
        );
        assert!(directory.join("graph-g.unreadable").is_file());
    }

    #[test]
    fn a_not_due_graph_waits_for_its_wake_at() {
        use provenant_core::{DurationMicros, WallTime};
        let now = WallTime::from_micros(1_000_000).unwrap();
        let wake_at = now
            .checked_add(DurationMicros::from_seconds(60).unwrap())
            .unwrap();
        let mut checkpoint: provenant_fabric_runtime::graph::GraphCheckpoint =
            serde_json::from_value(serde_json::json!({
                "schema_version": 1,
                "graph_id": "not-due",
                "plan_digest": "digest",
                "nodes": [],
            }))
            .unwrap();
        assert_eq!(not_due_visit(&checkpoint, now), crate::tick::Visit::Nothing);
        checkpoint.wake_at = Some(wake_at);
        assert_eq!(
            not_due_visit(&checkpoint, now),
            crate::tick::Visit::StuckUntil(wake_at)
        );
        checkpoint.wake_at = Some(now);
        assert_eq!(not_due_visit(&checkpoint, now), crate::tick::Visit::Nothing);
        checkpoint.cancelled = true;
        checkpoint.wake_at = Some(wake_at);
        assert_eq!(not_due_visit(&checkpoint, now), crate::tick::Visit::Stuck);
    }

    #[derive(Default)]
    struct HygieneFixture {
        head: String,
        tracked: bool,
        untracked: bool,
        format_changes: bool,
        format_fails: bool,
        commit_fails: bool,
        formats: usize,
        commits: usize,
        reconciled: Option<String>,
    }

    impl HygieneTransaction for HygieneFixture {
        fn reconcile_commit(&mut self) -> Result<Option<String>, String> {
            Ok(self.reconciled.take())
        }

        fn head(&mut self) -> Result<String, String> {
            Ok(self.head.clone())
        }

        fn has_edits(&mut self) -> Result<bool, String> {
            Ok(self.tracked || self.untracked)
        }

        fn format(&mut self) -> Result<(), String> {
            self.formats += 1;
            if self.format_fails {
                return Err("formatter failed".into());
            }
            self.tracked = self.format_changes;
            Ok(())
        }

        fn commit_format(&mut self, expected_head: &str) -> Result<(), String> {
            assert_eq!(self.head, expected_head);
            self.commits += 1;
            if self.commit_fails {
                return Err("commit failed".into());
            }
            self.tracked = false;
            self.head = "formatted".into();
            Ok(())
        }
    }

    #[test]
    fn hygiene_preserves_the_attempt_handoff_and_commits_formatter_changes() {
        use provenant_records::graph::HygieneOutcomeKind;
        let mut fixture = HygieneFixture {
            head: "writer".into(),
            format_changes: true,
            ..Default::default()
        };
        let (outcome, diagnostic) =
            run_hygiene(&mut fixture, "input", "writer", Some("handoff".into()));
        assert_eq!(outcome.kind, HygieneOutcomeKind::Clean);
        assert_eq!(outcome.before_head.as_deref(), Some("writer"));
        assert_eq!(outcome.after_head.as_deref(), Some("formatted"));
        assert_eq!(outcome.handoff.as_deref(), Some("handoff"));
        assert_eq!((fixture.formats, fixture.commits), (1, 1));
        assert!(diagnostic.is_none());
    }

    #[test]
    fn hygiene_refuses_writer_edits_and_compares_the_attempt_heads() {
        use provenant_records::graph::HygieneOutcomeKind;
        for (tracked, untracked) in [(true, false), (false, true)] {
            let mut fixture = HygieneFixture {
                head: "input".into(),
                tracked,
                untracked,
                ..Default::default()
            };
            let (outcome, _) = run_hygiene(&mut fixture, "input", "input", None);
            assert_eq!(outcome.kind, HygieneOutcomeKind::UncommittedEdits);
            assert_eq!((fixture.formats, fixture.commits), (0, 0));
        }
        let mut fixture = HygieneFixture {
            head: "input".into(),
            ..Default::default()
        };
        let (outcome, _) = run_hygiene(&mut fixture, "input", "input", None);
        assert_eq!(outcome.kind, HygieneOutcomeKind::NoCommit);
        assert_eq!((fixture.formats, fixture.commits), (0, 0));
    }

    #[test]
    fn hygiene_reports_formatter_and_commit_failures_without_losing_handoff() {
        use provenant_records::graph::HygieneOutcomeKind;
        for format_fails in [true, false] {
            let mut fixture = HygieneFixture {
                head: "writer".into(),
                format_changes: true,
                format_fails,
                commit_fails: !format_fails,
                ..Default::default()
            };
            let (outcome, diagnostic) =
                run_hygiene(&mut fixture, "input", "writer", Some("retain".into()));
            assert_eq!(outcome.kind, HygieneOutcomeKind::Error);
            assert_eq!(outcome.after_head.as_deref(), Some("writer"));
            assert_eq!(outcome.handoff.as_deref(), Some("retain"));
            assert!(diagnostic.is_some());
        }
    }

    #[test]
    fn hygiene_replays_a_committed_operation_without_formatting_again() {
        use provenant_records::graph::HygieneOutcomeKind;
        let mut fixture = HygieneFixture {
            head: "formatted".into(),
            reconciled: Some("formatted".into()),
            ..Default::default()
        };
        let (outcome, diagnostic) = run_hygiene(&mut fixture, "input", "writer", None);
        assert_eq!(outcome.kind, HygieneOutcomeKind::Clean);
        assert_eq!(outcome.before_head.as_deref(), Some("writer"));
        assert_eq!(outcome.after_head.as_deref(), Some("formatted"));
        assert_eq!((fixture.formats, fixture.commits), (0, 0));
        assert!(diagnostic.is_none());
    }

    // A real launch-time submission preflight, not just target lowering: the
    // reused checkout is held by an unsettled attempt's writer reservation, so
    // the refusal must name that holder and the exact reconcile command and
    // must never advise committing or preserving its edits.
    // Spec: docs/specs/run-launch.md#writer-binding
    #[test]
    fn a_held_reused_linked_checkout_refuses_at_submission_with_holder_and_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let rig = crate::worktree_tests::repository()?;
        crate::worktree_tests::git(
            &rig,
            &[
                "worktree",
                "add",
                "-qb",
                "reuse-held",
                ".worktrees/reuse-held",
            ],
        )?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &provenant_confinement::worktrees::SystemWorkerObserver,
        };
        let facts = provenant_confinement::worktrees::RepoFacts::default();
        let worktree = rig.project.join(".worktrees/reuse-held");
        let relative = ".worktrees/reuse-held";
        let request = provenant_run::resolve_writer(
            roots.state.as_path(),
            &rig.project,
            Path::new(relative),
        )?;
        let prepared = provenant_run::prepare_writer_with_facts(
            &request,
            roots.state.as_path(),
            factory.context.identity.project,
            &facts,
        )?;
        let holder = provenant_core::AttemptId::from_bytes([53; 16]);
        let binding = provenant_supervisor::custody::WriterBinding::from_verified(
            prepared.worktree.repo().root_dir(),
            prepared.worktree.repo().private_dir(),
            prepared.branch.as_str(),
            prepared.base(),
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        let slot = rig
            .state
            .join("worktrees")
            .join(factory.context.identity.project.to_string())
            .join(provenant_confinement::worktrees::state_dir_name(&worktree));
        let clock = provenant_os::clock::SystemClock;
        let cancel = CancelToken::new();
        let _lease = provenant_supervisor::fixture::acquire_writer_with_binding(
            provenant_os::fs::Directory::open_anchor(&slot)?,
            provenant_records::custody::Scope {
                attempt: holder,
                generation: 1,
            },
            binding,
            provenant_core::WaitBudget::nonblocking(clock.mono_now()),
            &cancel,
            &clock,
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;

        // This is the document shape a reused `--branch`/`--pr` launch binds:
        // a worktree, and no `new_worktree` provisioning intent.
        let mut document: provenant_fabric_runtime::graph::GraphDocument =
            serde_json::from_value(serde_json::json!({
                "schema_version": 1, "graph_id": "held-reuse", "nodes": [
                    {"id":"writer", "access":"worktree_write", "prompt":"Repair",
                     "route":{"alias":"senior"}, "worktree":".worktrees/reuse-held"}
                ]
            }))?;
        let expanded = document.clone();
        // The holder's work key is injected instead of read from a live run
        // record, so this fixture runs on Linux CI as well as macOS. The
        // reservation itself is still real and observed by the preflight.
        let holder_key = provenant_records::WorkKey::new(
            factory.context.identity.project,
            "held-reuse",
            "writer",
            1,
        )?;
        let refusals =
            super::preflight_writer_worktrees(&factory, &facts, &mut document, &expanded, &|_| {
                Some(holder_key.clone())
            })?;
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        let (_, _, refusal) = &refusals[0];
        assert!(refusal.reason.contains("reuse-held"), "{refusal:?}");
        assert!(refusal.reason.contains(&holder.to_string()), "{refusal:?}");
        assert!(refusal.next.contains(&holder.to_string()), "{refusal:?}");
        // The remedy names a target the real CLI grammar accepts, not a raw
        // attempt id. Spec: docs/specs/run-launch.md#writer-binding
        let target = refusal
            .next
            .split_once("`provenant reconcile ")
            .and_then(|(_, tail)| tail.split_once('`'))
            .map(|(target, _)| target)
            .ok_or("reconcile target in remedy")?;
        let parsed = provenant_cli::target::Target::parse(target)?;
        assert_eq!(parsed.to_string(), holder_key.to_string(), "{refusal:?}");
        assert!(
            !refusal.reason.contains("commit or preserve"),
            "{refusal:?}"
        );
        assert!(!refusal.next.contains("commit or preserve"), "{refusal:?}");
        Ok(())
    }

    // Spec: docs/specs/fabric.md#checkpoint-envelope
    #[test]
    fn sealed_checkpoint_without_template_resumes_through_front_door_and_lands()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{
            FileJournal, GraphCheckpoint, GraphExecution, GraphJournal, NodeState,
            ReviewSettlement, landing_reviews,
        };
        let rig = crate::worktree_tests::repository()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &provenant_confinement::worktrees::SystemWorkerObserver,
        };
        let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../crates/fabric-runtime/src/fixtures/graph-checkpoint.json"
        ))?;
        let mut execution: GraphExecution = serde_json::from_value(fixture["execution"].clone())?;
        execution.directory = rig.project.clone();
        assert!(execution.document.submission_patch.is_none());
        assert!(execution.document.nodes[0].template.is_none());
        let mut checkpoint: GraphCheckpoint =
            serde_json::from_value(fixture["checkpoint"].clone())?;
        let head = provenant_core::GitOid::parse(&"a".repeat(40))?;
        let review = ReviewSettlement {
            attempt_id: provenant_core::AttemptId::from_bytes([7; 16]),
            head,
            base: None,
            verdict: provenant_records::workflow::ReviewVerdict::Approve,
            independent: true,
        };
        checkpoint.nodes[0].review_settlement = Some(review.clone());
        // A sealed terminal fixture has already drained its attached children.
        checkpoint.nodes[0].children_cancelled = true;
        let project = factory.context.identity.project;
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        {
            let mut journal = FileJournal::open(
                &roots.state,
                project,
                "g-test",
                budget,
                &cancel,
                &factory.clock,
            )?;
            journal.bind(execution.clone())?;
            journal.save(&checkpoint)?;
        }
        let path = roots
            .state
            .as_path()
            .join(format!("fabric/graphs/{project}/graph-g-test.json"));
        let stored = std::fs::read(&path)?;
        let run = factory.graph(
            GraphInput::Resume {
                extra: Default::default(),
                document: "g-test".into(),
                extend: Vec::new(),
            },
            budget,
            &cancel,
        )?;
        assert_eq!(run.checkpoint.nodes[0].state, NodeState::Succeeded);
        assert_eq!(run.checkpoint.plan_digest, checkpoint.plan_digest);
        assert!(run.advance_note.is_none(), "{:?}", run.advance_note);
        let rebound = FileJournal::execution(&roots.state, project, "g-test")?.unwrap();
        assert_eq!(rebound.document, execution.document);
        let landed = landing_reviews(&roots.state, project, head)?;
        assert_eq!(landed.reviews, vec![review]);
        assert!(landed.unusable.is_empty());
        assert_eq!(std::fs::read(&path)?, stored);
        Ok(())
    }

    // Spec: docs/specs/state.md#graph-checkpoints-cover-persisted-text
    #[test]
    fn nested_graph_selectors_refuse_symlinked_scratch_directories()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{
            FileJournal, GraphCheckpoint, GraphExecution, GraphJournal,
        };

        if super::super::peer_tests::host_test(
            "fabric::graph_execution::tests::nested_graph_selectors_refuse_symlinked_scratch_directories",
        )? {
            return Ok(());
        }
        for component in [
            ".provenant",
            ".provenant/scratch",
            ".provenant/scratch/graphs",
        ] {
            let rig = crate::worktree_tests::repository()?;
            let nested = rig.project.join("nested/directory");
            let graphs = rig.project.join(".provenant/scratch/graphs");
            std::fs::create_dir_all(&nested)?;
            std::fs::create_dir_all(&graphs)?;
            let document = serde_json::to_vec(&serde_json::json!({
                "schema_version": 1, "graph_id": "nested-selector", "nodes": []
            }))?;
            let source = graphs.join("plan.json");
            std::fs::write(&source, &document)?;
            let digest = provenant_records::CanonicalV1::file_digest(&document).to_string();
            let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
            let factory = Factory {
                context: Context::open(roots, &rig.home, &nested)?,
                project_attribution: false,
                clock: SystemClock,
                backoff: ThreadPause,
                executor: SystemExecutor::new(1)?,
                home: rig.home.clone(),
                cwd: nested,
                assets: rig.project.clone(),
                host_launch: None,
                workers: &provenant_confinement::worktrees::SystemWorkerObserver,
            };
            for selector in ["plan.json", source.to_str().ok_or("graph path")?, &digest] {
                let (id, graph) = factory.resolve_graph(selector)?;
                assert_eq!(id, "nested-selector");
                assert_eq!(graph?.graph_id, id);
            }
            // A corrupt exact ID remains resolved, with its typed error intact
            // for resume; status/cancel still have the graph identity.
            let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
                "../../crates/fabric-runtime/src/fixtures/graph-checkpoint.json"
            ))?;
            let corrupt_id = "broken-checkpoint";
            let mut execution: GraphExecution =
                serde_json::from_value(fixture["execution"].clone())?;
            execution.directory = rig.project.clone();
            execution.document.graph_id = corrupt_id.into();
            let mut corrupt: GraphCheckpoint =
                serde_json::from_value(fixture["checkpoint"].clone())?;
            corrupt.graph_id = corrupt_id.into();
            let corrupt_path = factory
                .context
                .roots
                .state
                .as_path()
                .join("fabric/graphs")
                .join(factory.context.identity.project.to_string())
                .join(format!("graph-{corrupt_id}.json"));
            let cancel = CancelToken::new();
            let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
            {
                let mut journal = FileJournal::open(
                    &factory.context.roots.state,
                    factory.context.identity.project,
                    corrupt_id,
                    budget,
                    &cancel,
                    &factory.clock,
                )?;
                journal.bind(execution)?;
                journal.prepare_fixture_checkpoint(&mut corrupt)?;
                journal.save(&corrupt)?;
            }
            let mut stored: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&corrupt_path)?)?;
            stored["digest"] = format!("sha256:{}", "0".repeat(64)).into();
            std::fs::write(&corrupt_path, serde_json::to_vec(&stored)?)?;
            let (id, resolved_document) = factory.resolve_graph(corrupt_id)?;
            assert_eq!(id, corrupt_id);
            let error = resolved_document.unwrap_err();
            assert_eq!(error.code(), "bad_digest");
            assert!(error.to_string().contains(corrupt_id));
            let resume_error = graph_journal_error(error);
            assert!(format!("{resume_error:?}").contains(corrupt_id));

            // The exception grants the scratch graph directory, not sibling
            // documents elsewhere in the enclosing checkout.
            let sibling = rig.project.join("sibling.json");
            std::fs::write(&sibling, &document)?;
            assert!(matches!(
                factory.resolve_graph(sibling.to_str().ok_or("sibling path")?),
                Err(FacadeError::ConfinementRefused { .. })
            ));

            let directory = rig.project.join(component);
            let external = rig.root.join("external-graphs");
            std::fs::rename(&directory, &external)?;
            std::os::unix::fs::symlink(&external, &directory)?;
            for selector in ["plan.json", source.to_str().ok_or("graph path")?] {
                assert!(
                    matches!(
                        factory.resolve_graph(selector),
                        Err(FacadeError::ConfinementRefused { .. })
                    ),
                    "accepted {selector} through linked {component}"
                );
            }
            assert!(matches!(
                factory.resolve_graph(&digest),
                Err(FacadeError::DispatchRefused { .. })
            ));
        }
        Ok(())
    }
}
