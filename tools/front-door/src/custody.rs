//! Command projection and host lifecycle effects for the single custody ledger.
use crate::{emit, fail, roots};
use provenant_cli::{Globals, Status};
use provenant_core::{CancelToken, Clock, ProjectId, Roots};
use provenant_fabric_store::{HostStore, Request};
use provenant_os::clock::SystemClock;
use provenant_records::{CommandResult, Outcome, custody::*};
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};
type Error = Box<dyn std::error::Error>;

/// Preserve the chair selection when continuing a custody inventory.
pub(crate) fn custody_page_command(session: Option<&str>, cursor: Option<u64>) -> String {
    let mut command = String::from("status --mine");
    if let Some(session) = session {
        command.push_str(" --session ");
        command.push_str(&provenant_os::shell::quote_portable(session));
    }
    if let Some(cursor) = cursor {
        command.push_str(&format!(" --cursor {cursor}"));
    }
    command
}

/// Host-backed adapter for confinement's retirement port. It opens the one
/// custody store per operation so every receipt and state transition uses the
/// current host database revision.
pub struct RetirementWriter<'a> {
    store: HostStore,
    project: ProjectId,
    chair: Chair,
    clock: &'a dyn Clock,
    cancel: &'a CancelToken,
}

impl<'a> RetirementWriter<'a> {
    pub fn open(
        roots: &'a Roots,
        project: ProjectId,
        chair: Chair,
        clock: &'a dyn Clock,
        cancel: &'a CancelToken,
    ) -> Result<Self, provenant_confinement::worktrees::WorktreeError> {
        let request = Request { clock, cancel };
        let store = HostStore::open(&roots.state, &request).map_err(Self::error)?;
        Ok(Self {
            store,
            project,
            chair,
            clock,
            cancel,
        })
    }

    fn request(&self) -> Request<'_> {
        Request {
            clock: self.clock,
            cancel: self.cancel,
        }
    }

    /// A cancelled store call is the sweep deadline or a fence, not a failure of
    /// the retirement authority: report it as `Cancelled` so callers stop quietly.
    pub(crate) fn error(
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> provenant_confinement::worktrees::WorktreeError {
        use provenant_confinement::worktrees::WorktreeError;
        let error: Box<dyn std::error::Error + Send + Sync> = Box::new(error);
        match error.downcast::<provenant_fabric_store::Error>() {
            Ok(store) if matches!(*store, provenant_fabric_store::Error::Cancelled) => {
                WorktreeError::Cancelled
            }
            Ok(store) => WorktreeError::Retirement(store),
            Err(other) => WorktreeError::Retirement(other),
        }
    }

    fn require_project(
        &self,
        project: ProjectId,
    ) -> Result<(), provenant_confinement::worktrees::WorktreeError> {
        if project == self.project {
            Ok(())
        } else {
            Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest)
        }
    }

    fn ensure_retirement_subjects(
        &self,
        record: &RetirementRecord,
        request: &Request<'_>,
    ) -> Result<(), provenant_confinement::worktrees::WorktreeError> {
        let subjects = record.subjects().cloned().collect::<Vec<_>>();
        if subjects.is_empty() {
            return Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest);
        }
        let holder = Holder::Chair {
            chair: self.chair.clone(),
        };
        let origin = match record.reference.origin {
            RefOrigin::Created => Origin::Provenant,
            RefOrigin::Adopted => Origin::External,
        };
        for subject in &subjects {
            let current = self
                .store
                .custody_item(record.project, subject, request)
                .map_err(Self::error)?;
            match current.as_ref().map(|item| &item.state) {
                Some(CustodyState::Active | CustodyState::Landed { .. }) => continue,
                Some(CustodyState::Retired { .. }) => {
                    return Err(
                        provenant_confinement::worktrees::WorktreeError::RegistrationUnconfirmed,
                    );
                }
                _ => {}
            }

            let mut source = None;
            for candidate in &subjects {
                if candidate == subject {
                    continue;
                }
                let item = self
                    .store
                    .custody_item(record.project, candidate, request)
                    .map_err(Self::error)?;
                if item.as_ref().is_some_and(|item| {
                    matches!(
                        &item.state,
                        CustodyState::Active | CustodyState::Landed { .. }
                    )
                }) {
                    source = Some(candidate.clone());
                    break;
                }
            }
            if let Some(source) = source {
                self.store
                    .ensure_custody_from_existing(record.project, subject, &source, request)
                    .map_err(Self::error)?;
            } else {
                self.store
                    .acquire_custody(record.project, subject, &holder, origin, request)
                    .map_err(Self::error)?;
            }
        }
        self.store
            .link_custody(record.project, &subjects, request)
            .map_err(Self::error)?;
        Ok(())
    }
}

impl provenant_confinement::worktrees::RetirementPort for RetirementWriter<'_> {
    fn begin_retirement(
        &self,
        intent: provenant_confinement::worktrees::RetirementIntent,
    ) -> Result<Option<RetirementRecord>, provenant_confinement::worktrees::WorktreeError> {
        self.require_project(intent.project)?;
        if intent.reference.repository != intent.project {
            return Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest);
        }
        if intent.decision.authority() != self.chair.actor {
            return Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest);
        }
        let request = self.request();
        let subject = intent.reference.custody_subject().map_err(Self::error)?;
        let planned = RetirementRecord::plan(
            intent.project,
            intent.related_subjects,
            intent.reference,
            intent.expected_tip,
            intent.decision,
        )
        .map_err(Self::error)?;
        if planned.subject != subject || !planned.valid_evidence() {
            return Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest);
        }
        let mut retirement_ids = std::collections::BTreeSet::new();
        for affected in planned.subjects() {
            if let Some(item) = self
                .store
                .custody_item(intent.project, affected, &request)
                .map_err(Self::error)?
                && let CustodyState::Retired { retirement_id } = item.state
            {
                retirement_ids.insert(retirement_id);
            }
        }
        if retirement_ids.len() > 1 {
            return Err(provenant_confinement::worktrees::WorktreeError::IdentityChanged);
        }
        if let Some(retirement_id) = retirement_ids.into_iter().next() {
            let record = self
                .store
                .retirement(intent.project, &retirement_id, &request)
                .map_err(Self::error)?
                .ok_or_else(|| Self::error(provenant_fabric_store::Error::NotFound))?;
            let mut requested_related = planned.related_subjects.clone();
            requested_related.sort_by(|left, right| {
                (left.kind.as_str(), &left.id).cmp(&(right.kind.as_str(), &right.id))
            });
            requested_related.dedup();
            if record.project != intent.project
                || record.subject != subject
                || requested_related != record.related_subjects
                || record.reference != planned.reference
                || record.expected_tip != planned.expected_tip
                || !record.decision.permits_replay(&planned.decision)
                || !planned
                    .decision
                    .valid_for(&planned.related_subjects, planned.expected_tip)
                || !record.valid_evidence()
            {
                return Err(
                    provenant_confinement::worktrees::WorktreeError::RegistrationUnconfirmed,
                );
            }
            return Ok(Some(record));
        }

        self.ensure_retirement_subjects(&planned, &request)?;
        self.store
            .start_retirement(&planned, &request)
            .map(Some)
            .map_err(Self::error)
    }

    fn retirement_for_subject(
        &self,
        project: ProjectId,
        subject: &Subject,
    ) -> Result<Option<RetirementRecord>, provenant_confinement::worktrees::WorktreeError> {
        self.require_project(project)?;
        let request = self.request();
        let Some(item) = self
            .store
            .custody_item(project, subject, &request)
            .map_err(Self::error)?
        else {
            return Ok(None);
        };
        let CustodyState::Retired { retirement_id } = item.state else {
            return Ok(None);
        };
        let record = self
            .store
            .retirement(project, &retirement_id, &request)
            .map_err(Self::error)?
            .ok_or_else(|| Self::error(provenant_fabric_store::Error::NotFound))?;
        if !record.owns_subject(subject) || !record.valid_evidence() {
            return Err(provenant_confinement::worktrees::WorktreeError::RegistrationUnconfirmed);
        }
        Ok(Some(record))
    }

    fn pending_retirements(
        &self,
        project: ProjectId,
    ) -> Result<Vec<RetirementRecord>, provenant_confinement::worktrees::WorktreeError> {
        self.require_project(project)?;
        let request = self.request();
        pending_retirements(&self.store, project, &request)
    }

    fn advance_retirement(
        &self,
        record: &RetirementRecord,
        step: RetirementStep,
        state: RetirementStepState,
    ) -> Result<RetirementRecord, provenant_confinement::worktrees::WorktreeError> {
        self.require_project(record.project)?;
        let request = self.request();
        self.store
            .set_retirement_step(
                record.project,
                &record.id,
                record.revision,
                RetirementStepOutcome { step, state },
                &request,
            )
            .map_err(Self::error)
    }
}

#[allow(clippy::disallowed_methods)] // Native read-only store open deadline.
fn read_only_open_deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

type StatusStream<'a> =
    &'a mut dyn FnMut(&serde_json::Value) -> Result<(), Box<dyn std::error::Error>>;

/// Read-only S2 view used by previews. It reads the same custody pointers and
/// lifecycle records as apply, while every lifecycle mutation is rejected.
pub(crate) struct RetirementReader<'a> {
    store: Option<HostStore>,
    project: ProjectId,
    clock: &'a dyn Clock,
    cancel: &'a CancelToken,
}

impl<'a> RetirementReader<'a> {
    pub(crate) fn open(
        roots: &'a Roots,
        project: ProjectId,
        clock: &'a dyn Clock,
        cancel: &'a CancelToken,
    ) -> Result<Self, provenant_confinement::worktrees::WorktreeError> {
        let store = HostStore::open_read_only(&roots.state, read_only_open_deadline())
            .map_err(RetirementWriter::error)?
            // The open deadline bounds acquisition, not the GC preview that
            // reuses this reader for every later ref candidate.
            .map(|store| store.live_read_only())
            .transpose()
            .map_err(RetirementWriter::error)?;
        Ok(Self {
            store,
            project,
            clock,
            cancel,
        })
    }

    fn request(&self) -> Request<'_> {
        Request {
            clock: self.clock,
            cancel: self.cancel,
        }
    }

    fn require_project(
        &self,
        project: ProjectId,
    ) -> Result<(), provenant_confinement::worktrees::WorktreeError> {
        if project == self.project {
            Ok(())
        } else {
            Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest)
        }
    }

    pub(crate) fn retirement_for_subject(
        &self,
        project: ProjectId,
        subject: &Subject,
    ) -> Result<Option<RetirementRecord>, provenant_confinement::worktrees::WorktreeError> {
        self.require_project(project)?;
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let request = self.request();
        let Some(item) = store
            .custody_item(project, subject, &request)
            .map_err(RetirementWriter::error)?
        else {
            return Ok(None);
        };
        let CustodyState::Retired { retirement_id } = item.state else {
            return Ok(None);
        };
        let Some(record) = store
            .retirement(project, &retirement_id, &request)
            .map_err(RetirementWriter::error)?
        else {
            return Err(RetirementWriter::error(
                provenant_fabric_store::Error::NotFound,
            ));
        };
        if record.id != retirement_id
            || record.project != project
            || !record.owns_subject(subject)
            || !record.valid_evidence()
        {
            return Err(provenant_confinement::worktrees::WorktreeError::IdentityChanged);
        }
        Ok(Some(record))
    }
}

fn pending_retirements(
    store: &HostStore,
    project: ProjectId,
    request: &Request<'_>,
) -> Result<Vec<RetirementRecord>, provenant_confinement::worktrees::WorktreeError> {
    store
        .pending_retirements(project, request)
        .map_err(RetirementWriter::error)
}

pub(crate) fn presence_with_census(
    record: &CustodyRecord,
    roots: &Roots,
    host: provenant_core::HostId,
    actor: provenant_core::ActorId,
    census: Option<&provenant_supervisor::census::Census>,
) -> HolderPresence {
    if let Holder::Attempt { attempt, .. } = record.holder {
        // A local process census cannot prove absence on another host.
        if record
            .holder
            .chair()
            .is_some_and(|chair| chair.host != host)
        {
            return HolderPresence::Unknown;
        }
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let context = provenant_run::ExecutionContext {
            state_root: roots.state.clone(),
            project_id: record.project,
            actor_id: actor,
            read_prompts: false,
        };
        let call = provenant_run::Request {
            clock: &clock,
            cancel: &cancel,
        };
        return match provenant_run::RunStore::open_read_only(&context, &call) {
            Ok(Some(store)) => match store.record(attempt, &call) {
                Ok(attempt)
                    if matches!(
                        attempt.state,
                        provenant_records::run::AttemptState::Terminal { .. }
                    ) =>
                {
                    HolderPresence::Unattended
                }
                Ok(attempt) => {
                    if matches!(
                        attempt.state,
                        provenant_records::run::AttemptState::Queued { .. }
                            | provenant_records::run::AttemptState::Starting { .. }
                    ) {
                        return HolderPresence::Unknown;
                    }
                    let presence = match census {
                        Some(census) => provenant_run::attempt_presence_with_census(
                            roots.state.as_path(),
                            &attempt,
                            census,
                        ),
                        None => provenant_run::attempt_presence_with_unavailable_census(
                            roots.state.as_path(),
                            &attempt,
                        ),
                    };
                    match presence {
                        Some(
                            provenant_run::AttemptPresence::Unattended
                            | provenant_run::AttemptPresence::Settling,
                        ) => HolderPresence::Unattended,
                        Some(provenant_run::AttemptPresence::Live) => HolderPresence::Live,
                        Some(provenant_run::AttemptPresence::Unknown) | None => {
                            HolderPresence::Unknown
                        }
                    }
                }
                Err(_) => HolderPresence::Unknown,
            },
            Ok(None) => HolderPresence::Unknown,
            Err(_) => HolderPresence::Unknown,
        };
    }
    let Some(chair) = record.holder.chair().filter(|chair| chair.host == host) else {
        return HolderPresence::Unknown;
    };
    let Some(process) = &chair.process else {
        return HolderPresence::Unknown;
    };
    use provenant_supervisor::census::{
        ProcessObservation, ProcessObserver, SystemProcessObserver,
    };
    match SystemProcessObserver.observe_topology(process.pid) {
        ProcessObservation::Present(fact)
            if !fact.zombie
                && fact.identity.boot == process.boot
                && fact.identity.native_start == process.native_start =>
        {
            HolderPresence::Live
        }
        ProcessObservation::Present(_) | ProcessObservation::Absent => HolderPresence::Unattended,
        ProcessObservation::Unknown(_) => HolderPresence::Unknown,
    }
}
fn context(
    resolved: &roots::Resolved,
    read_only: bool,
) -> Result<provenant_cli::fabric::Context, Error> {
    Ok(if read_only {
        provenant_cli::fabric::Context::open_read_only(
            resolved.roots.clone(),
            &resolved.home,
            &resolved.project,
        )?
    } else {
        provenant_cli::fabric::Context::open(
            resolved.roots.clone(),
            &resolved.home,
            &resolved.project,
        )?
    })
}
pub fn acquire(resolved: &roots::Resolved, subjects: &[Subject]) -> Result<(), Error> {
    let context = context(resolved, false)?;
    provenant_cli::fabric::acquire_custody(
        &context,
        &Holder::Chair {
            chair: provenant_cli::fabric::current_chair(&context)?,
        },
        subjects,
    );
    Ok(())
}
pub fn collect_cloud(
    resolved: &roots::Resolved,
    key: &str,
    branch: &str,
    worktree: &str,
) -> Result<(), Error> {
    let context = context(resolved, false)?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let ledger = HostStore::open(&resolved.roots.state, &call)?;
    let key = Subject::new(SubjectKind::CloudKey, key);
    let holder = Holder::Chair {
        chair: provenant_cli::fabric::current_chair(&context)?,
    };
    let subjects = [
        key.clone(),
        Subject::new(SubjectKind::Branch, branch),
        provenant_cli::fabric::checkout_subject(&resolved.roots, Path::new(worktree))?,
    ];
    let changes = ledger.acquire_custody_group(
        context.identity.project,
        &subjects,
        &holder,
        Origin::Provenant,
        &call,
    )?;
    provenant_fabric_runtime::custody::warn(&changes);
    ledger.change_custody_state(
        context.identity.project,
        &key,
        CustodyState::Released,
        holder.actor(),
        &call,
    )?;
    Ok(())
}

/// Safety valve for `release attempt:ID`: reclaim a writer lease fenced by an
/// undecodable attempt record whose owner is proved gone. The recorded custody
/// release already happened; this only clears the run-store lease it named and
/// is advisory, so a liveness failure warns instead of reversing that release.
fn release_unreadable_writer_lease(
    resolved: &roots::Resolved,
    project: ProjectId,
    actor: provenant_core::ActorId,
    id: provenant_core::AttemptId,
    clock: &dyn Clock,
    cancel: &CancelToken,
) {
    let context = provenant_run::ExecutionContext {
        state_root: resolved.roots.state.clone(),
        project_id: project,
        actor_id: actor,
        read_prompts: false,
    };
    let call = provenant_run::Request { clock, cancel };
    let outcome = (|| -> Result<Option<provenant_run::Reconciled>, Error> {
        let store = provenant_run::RunStore::open(&context, &call)?;
        Ok(store.release_unreadable_writer_lease(id, &call)?)
    })();
    match outcome {
        Ok(Some(provenant_run::Reconciled::UnreadableReleased { source, .. })) => {
            provenant_records::warning::warn(provenant_run::unreadable_record_warning(
                &source, true,
            ));
        }
        Ok(Some(provenant_run::Reconciled::Uncertain {
            reason: provenant_run::UncertainReason::UnreadableLivenessUnknown { source },
        })) => provenant_records::warning::warn(provenant_run::unreadable_record_warning(
            &source, false,
        )),
        // A readable record stays under normal custody; there is nothing for
        // this safety valve to do.
        Ok(_) => {}
        Err(error) => provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::UNREADABLE_RECORD_HELD,
                format!("writer lease for attempt {id} could not be inspected: {error}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::UNREADABLE_RECORD_HELD,
                ),
            )
            .subject(id.to_string()),
        ),
    }
}

pub fn command(globals: &Globals, subject: Subject, release: bool) -> u8 {
    let leaf = if release { "release" } else { "adopt" };
    let action = || -> Result<CustodyRecord, Error> {
        if provenant_cli::fabric::in_lane() {
            return Err("custody changes require the host chair".into());
        }
        let resolved = roots::resolve(
            globals,
            roots::Workspace::Checkout,
            roots::Product::Required,
        )?;
        let context = context(&resolved, false)?;
        let chair = provenant_cli::fabric::current_chair(&context)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let call = Request {
            clock: &clock,
            cancel: &cancel,
        };
        let ledger = HostStore::open(&resolved.roots.state, &call)?;
        if release {
            if let Some(old) = ledger.custody_item(context.identity.project, &subject, &call)?
                && !old.holder.belongs_to(&chair)
            {
                provenant_fabric_runtime::custody::warning(format_args!(
                    "acting on {} held by {:?}; action recorded",
                    subject, old.holder
                ));
            }
            let record = ledger.change_custody_state(
                context.identity.project,
                &subject,
                CustodyState::Released,
                Some(chair.actor),
                &call,
            )?;
            if subject.kind == SubjectKind::Attempt
                && let Ok(id) = provenant_core::AttemptId::parse(&subject.id)
            {
                release_unreadable_writer_lease(
                    &resolved,
                    context.identity.project,
                    chair.actor,
                    id,
                    &clock,
                    &cancel,
                );
            }
            Ok(record)
        } else {
            let change = ledger.acquire_custody(
                context.identity.project,
                &subject,
                &Holder::Chair { chair },
                Origin::Adopted,
                &call,
            )?;
            // Adopting a retired project restores it to scheduling: the
            // disposition fence is removed, while the registration and its
            // settings stay in place.
            if subject.kind == SubjectKind::Project {
                let target = match provenant_core::ProjectId::parse(&subject.id) {
                    Ok(project) => Some(project),
                    Err(_) => {
                        provenant_config::project_id_for_path(std::path::Path::new(&subject.id))
                    }
                };
                if let Some(target) = target
                    && let Err(error) = provenant_config::unfence_project(&resolved.roots, target)
                {
                    provenant_records::warning::warn(
                        provenant_records::warning::Warning::new(
                            provenant_records::warning::PROJECT_UNAVAILABLE,
                            format!(
                                "adopt could not clear the retirement fence for {target}: {error}"
                            ),
                            provenant_records::warning::detected_source(
                                provenant_records::warning::PROJECT_UNAVAILABLE,
                            ),
                        )
                        .subject(target.to_string()),
                    );
                }
            }
            provenant_fabric_runtime::custody::warn(std::slice::from_ref(&change));
            Ok(change.record)
        }
    };
    match action() {
        Ok(record) => emit(
            &CommandResult::new(leaf, Outcome::Ok, json!({"record":record})),
            globals,
            &format!("{leaf} {subject}\n"),
            false,
        ),
        Err(error) => fail(
            leaf,
            Outcome::Error,
            "CUSTODY",
            &error.to_string(),
            provenant_records::command_result::NextStep::condition(
                "resolve the reported custody condition, then rerun the command",
            ),
            globals,
        ),
    }
}
// The bounded read-only store boundary uses a real I/O deadline.
pub fn status(args: &Status, globals: &Globals) -> u8 {
    if args.custody_stream {
        return status_custody_stream(args, globals);
    }
    match status_data(args, globals, None) {
        Ok(result) => {
            let status: CustodyStatus = match serde_json::from_value(result.data.clone()) {
                Ok(status) => status,
                Err(error) => {
                    return fail(
                        "status",
                        Outcome::Error,
                        "CUSTODY",
                        &error.to_string(),
                        provenant_records::command_result::NextStep::condition(
                            "resolve the reported custody condition, then rerun `provenant status`",
                        ),
                        globals,
                    );
                }
            };
            let mut lines = status
                .items
                .iter()
                .map(|item| {
                    if globals.full {
                        format!(
                            "{} project={} {:?} {:?}",
                            item.record.subject,
                            item.record.project,
                            item.presence,
                            item.record.holder
                        )
                    } else {
                        format!(
                            "{} {}",
                            item.record.subject,
                            match item.presence {
                                HolderPresence::Live => "active",
                                HolderPresence::Unattended => "unattended",
                                HolderPresence::Unknown => "unknown",
                            }
                        )
                    }
                })
                .collect::<Vec<_>>();
            if let Some(cursor) = status.next {
                lines.push(format!(
                    "more: provenant {}",
                    custody_page_command(args.custody_session.as_deref(), Some(cursor))
                ));
            }
            if lines.is_empty() {
                lines.push(if args.adoptable {
                    "no adoptable custody".into()
                } else {
                    "no active custody".into()
                });
            }
            emit(&result, globals, &format!("{}\n", lines.join("\n")), true)
        }
        Err(error) => fail(
            "status",
            Outcome::Error,
            "CUSTODY",
            &error.to_string(),
            provenant_records::command_result::NextStep::condition(
                "resolve the reported custody condition, then rerun `provenant status`",
            ),
            globals,
        ),
    }
}

fn status_custody_stream(args: &Status, globals: &Globals) -> u8 {
    let mut emit = |value: &serde_json::Value| -> Result<(), Box<dyn std::error::Error>> {
        crate::output::write_json_line_and_flush(value)?;
        Ok(())
    };
    let result = status_data_with_stream(args, globals, None, Some(&mut emit));
    match result {
        Ok(_) => 0,
        Err(error) => fail(
            "status",
            Outcome::Error,
            "CUSTODY",
            &error.to_string(),
            provenant_records::command_result::NextStep::condition(
                "resolve the reported custody condition, then rerun `provenant status`",
            ),
            globals,
        ),
    }
}

pub(crate) fn status_data(
    args: &Status,
    globals: &Globals,
    chair: Option<provenant_records::custody::Chair>,
) -> Result<CommandResult<serde_json::Value>, Box<dyn std::error::Error>> {
    status_data_with_stream(args, globals, chair, None)
}

fn status_data_with_stream(
    args: &Status,
    globals: &Globals,
    chair: Option<provenant_records::custody::Chair>,
    mut stream: Option<StatusStream<'_>>,
) -> Result<CommandResult<serde_json::Value>, Box<dyn std::error::Error>> {
    let resolved = roots::resolve(
        globals,
        roots::Workspace::Checkout,
        roots::Product::Required,
    )?;
    let context = context(&resolved, true)?;
    let mut chair = match chair {
        Some(chair) => chair,
        None => provenant_cli::fabric::current_chair(&context)?,
    };
    if let Some(session) = &args.custody_session {
        chair.session = Some(session.clone());
    }
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let ledger = HostStore::open_read_only(&resolved.roots.state, read_only_open_deadline())?;
    let query = CustodyQuery {
        project: globals.project.as_ref().map(|_| context.identity.project),
        state: Some(StateKind::Active),
        after: args.cursor.unwrap_or(0),
        limit: args.limit.min(100),
        ..Default::default()
    };
    let (records, next) = match ledger {
        Some(ledger) => ledger.custody_with_cursors(&query, &call)?,
        None => (Vec::new(), None),
    };
    let header = json!({"total": records.len(), "next": next});
    if args.custody_stream
        && let Some(emit) = stream.as_mut()
    {
        (*emit)(&header)?;
    }
    let mut census = None;
    let mut items = Vec::new();
    let mut stream_items = Vec::new();
    for (cursor, record) in &records {
        if matches!(&record.holder, Holder::Attempt { .. }) && census.is_none() {
            census = Some(
                provenant_supervisor::census::ProcessObserver::census(
                    &provenant_supervisor::census::SystemProcessObserver,
                    provenant_supervisor::census::MAX_CENSUS_ENTRIES,
                )
                .ok(),
            );
        }
        let presence = presence_with_census(
            record,
            &resolved.roots,
            context.identity.inbox.host,
            context.identity.inbox.actor,
            census.as_ref().and_then(Option::as_ref),
        );
        let mine = record.holder.belongs_to(&chair);
        let include = if args.adoptable {
            presence == HolderPresence::Unattended
        } else {
            mine || presence == HolderPresence::Unattended
        };
        if args.custody_stream {
            let item = include.then(|| {
                json!({
                    "subject": record.subject.to_string(),
                    "project": record.project.to_string(),
                    "presence": presence,
                    "mine": mine,
                })
            });
            let stream_item = json!({"cursor": cursor, "item": item});
            if let Some(emit) = stream.as_mut() {
                (*emit)(&stream_item)?;
            }
            stream_items.push(stream_item);
        }
        if include {
            items.push(CustodyView {
                record: record.clone(),
                presence,
                mine,
            });
        }
    }
    let data = if args.custody_stream {
        json!({
            "header": header,
            "items": stream_items,
        })
    } else {
        serde_json::to_value(CustodyStatus { items, next })?
    };
    Ok(CommandResult::new("status", Outcome::Ok, data))
}

/// Settlement releases the attempt, retaining unlanded writer artefacts for adoption.
pub fn settle_attempt(
    roots: &Roots,
    record: &provenant_records::run::AttemptRecord,
    request: &provenant_records::run::CanonicalRequest,
    actor: provenant_core::ActorId,
) -> Result<(), Error> {
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let ledger = HostStore::open(&roots.state, &call)?;
    let project = record.project_id;
    let subject = Subject::new(SubjectKind::Attempt, record.attempt_id.to_string());
    let previous = ledger.custody_item(project, &subject, &call)?;
    let holder = previous
        .as_ref()
        .map(|item| item.holder.clone())
        .unwrap_or(Holder::Attempt {
            attempt: record.attempt_id,
            chair: request.chair.clone(),
        });
    if let Some(delivery) = &record.delivery {
        if let provenant_records::run::WriterDeliveryState::Delivered {
            pull_request: Some(pr),
            ..
        } = &delivery.state
        {
            let id = pr
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .ok_or("empty PR reference")?;
            let subjects = [
                Subject::new(SubjectKind::Pr, id),
                Subject::new(SubjectKind::Branch, &delivery.branch),
            ];
            // Replaying settlement must not reactivate landed or released artefacts.
            for subject in &subjects {
                if ledger.custody_item(project, subject, &call)?.is_none() {
                    ledger.acquire_custody(project, subject, &holder, Origin::Provenant, &call)?;
                }
            }
            ledger.link_custody(project, &subjects, &call)?;
        }
        if request.task.deliver.as_ref().is_some_and(|intent| {
            matches!(
                intent.mode,
                provenant_records::run::DeliveryMode::Integrate(_)
            )
        }) && let Some(integration) = &delivery.integration
        {
            let evidence = LandedEvidence {
                predicate: LandingPredicate::Landed,
                source: LandingSource::IntegrationTarget {
                    reference: integration.target.clone(),
                    commit: integration.integrated,
                },
            };
            if let Some(item) = &previous {
                for subject in &item.links {
                    if matches!(subject.kind, SubjectKind::Branch | SubjectKind::Worktree)
                        && ledger.custody_item(project, subject, &call)?.is_some()
                    {
                        ledger.change_custody_state(
                            project,
                            subject,
                            CustodyState::Landed {
                                evidence: evidence.clone(),
                            },
                            Some(actor),
                            &call,
                        )?;
                    }
                }
            }
        }
    }
    if previous.is_some() {
        ledger.change_custody_state(
            project,
            &subject,
            CustodyState::Released,
            Some(actor),
            &call,
        )?;
    }
    Ok(())
}

pub fn settle_graph(
    roots: &Roots,
    project: provenant_core::ProjectId,
    graph: &str,
    actor: provenant_core::ActorId,
) -> Result<(), Error> {
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let ledger = HostStore::open(&roots.state, &call)?;
    let subject = Subject::new(SubjectKind::Graph, graph);
    if ledger.custody_item(project, &subject, &call)?.is_some() {
        ledger.change_custody_state(
            project,
            &subject,
            CustodyState::Released,
            Some(actor),
            &call,
        )?;
    }
    Ok(())
}

/// Called once at the landing owner's settlement point; no deletion or retention policy.
pub fn settle_landing(
    project: Option<&Path>,
    state: &Path,
    record: &provenant_records::landing::LandingRecord,
    workers: &dyn provenant_confinement::worktrees::WorkerObserver,
) -> Result<(), Error> {
    let Some(project) = project else {
        return Ok(());
    };
    let globals = Globals {
        project: Some(project.to_owned()),
        state_dir: Some(state.to_owned()),
        ..Default::default()
    };
    let resolved = roots::resolve(
        &globals,
        roots::Workspace::Checkout,
        roots::Product::Required,
    )?;
    let context = context(&resolved, false)?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let ledger = HostStore::open(&resolved.roots.state, &call)?;
    let holder = Holder::Chair {
        chair: provenant_cli::fabric::current_chair(&context)?,
    };
    for member in &record.request.members {
        let subject = Subject::new(SubjectKind::Pr, member.pr.to_string());
        if ledger
            .custody_item(context.identity.project, &subject, &call)?
            .is_none()
        {
            ledger.acquire_custody(
                context.identity.project,
                &subject,
                &holder,
                Origin::Provenant,
                &call,
            )?;
        }
        if let Some(provenant_records::landing::MemberOutcome::Landed { commit }) =
            record.outcomes.get(&member.pr)
        {
            let evidence = LandedEvidence {
                predicate: LandingPredicate::Landed,
                source: LandingSource::ForgeMerged {
                    pr: member.pr.to_string(),
                    head: member
                        .head
                        .as_deref()
                        .ok_or("landed member has no pinned head")?
                        .parse()?,
                    merge_commit: commit.as_deref().map(str::parse).transpose()?,
                },
            };
            let pr = ledger
                .custody_item(context.identity.project, &subject, &call)?
                .ok_or("PR custody missing")?;
            let mut artefacts = pr.links.clone();
            artefacts.push(subject.clone());
            let mut index = 0;
            while index < artefacts.len() {
                let item = artefacts[index].clone();
                index += 1;
                if !matches!(
                    item.kind,
                    SubjectKind::Pr | SubjectKind::Branch | SubjectKind::Worktree
                ) {
                    continue;
                }
                if let Some(linked) = ledger.custody_item(context.identity.project, &item, &call)? {
                    for link in linked.links {
                        if matches!(link.kind, SubjectKind::Branch | SubjectKind::Worktree)
                            && !artefacts.contains(&link)
                        {
                            artefacts.push(link);
                        }
                    }
                    ledger.change_custody_state(
                        context.identity.project,
                        &item,
                        CustodyState::Landed {
                            evidence: evidence.clone(),
                        },
                        holder.actor(),
                        &call,
                    )?;
                }
            }
            if let Err(error) =
                crate::worktrees::retention_event(&resolved, &artefacts, &evidence, workers)
            {
                provenant_fabric_runtime::custody::warning(format!(
                    "merge retention will retry: {error}"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod cancellation_tests {
    use super::RetirementWriter;
    use provenant_confinement::worktrees::WorktreeError;

    // Spec: docs/specs/disk.md#bounded-sweeps
    #[test]
    fn a_cancelled_store_call_is_cancellation_not_a_retirement_failure() {
        assert!(matches!(
            RetirementWriter::error(provenant_fabric_store::Error::Cancelled),
            WorktreeError::Cancelled
        ));
        assert!(matches!(
            RetirementWriter::error(provenant_fabric_store::Error::NotFound),
            WorktreeError::Retirement(_)
        ));
    }
}
