use super::*;

#[cfg(test)]
thread_local! {
    static TEST_UNCERTAIN_HANDOFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static TEST_CANCEL_INSIDE_LAUNCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Obstruct the attempt's exit path with a directory after its publication
    /// reservation, so every never-spawned exit write fails until removed.
    pub(super) static TEST_OBSTRUCT_EXIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_HANDOFF_FAILURE: std::cell::RefCell<Option<RunError>> = const { std::cell::RefCell::new(None) };
}

fn typed_local(
    policy: &provenant_records::policy::Policy,
    phase: &str,
    error: &RunError,
) -> HandOff {
    if let RunError::Admission(error) = error
        && let Some(fact) = error.resource_fact()
    {
        return HandOff::Resource {
            message: format!("{phase}: {error}"),
            fact,
        };
    }
    if let RunError::Confinement(permission) = error
        && let Some(fact) = permission.resource_fact()
    {
        return HandOff::Resource {
            message: format!("{phase}: {error}"),
            fact,
        };
    }
    let cause = match error {
        RunError::Confinement(
            provenant_confinement::permissions::PermissionError::BackendNotAvailable(
                provenant_confinement::permissions::AvailabilityReason::UnsupportedPlatform,
            ),
        ) => Some(CauseKind::UnsupportedPlatform),
        RunError::DeliveryPrepare {
            step: crate::DeliveryPrepareStep::CredentialHelper,
            ..
        } => Some(CauseKind::DeliveryPrepareCredentialHelper),
        _ => None,
    };
    let message = format!("{phase}: {error}");
    let class = error.boundary_class();
    if class != provenant_records::policy::Boundary::None {
        let code = match class {
            provenant_records::policy::Boundary::Credentials => {
                "PREPARATION_PREPARE_WITH_CREDENTIALS"
            }
            provenant_records::policy::Boundary::OtherWork => {
                "HAND_OFF_RUNSTORE_HAND_OFF_GIT_ISOLATION"
            }
            provenant_records::policy::Boundary::Operation => {
                "ARTIFACTS_RUNSTORE_ARTIFACT_BYTES_DATA_INTEGRITY"
            }
            provenant_records::policy::Boundary::Authority => {
                "HAND_OFF_RUNSTORE_HAND_OFF_AUTHORITY"
            }
            provenant_records::policy::Boundary::None => {
                return HandOff::Local(message);
            }
        };
        let message = policy.boundary_error(
            code,
            provenant_records::policy::Facts::violation(&message),
            message,
        );
        HandOff::Boundary {
            message,
            class,
            cause,
        }
    } else if let Some(cause) = cause {
        HandOff::TypedLocal { message, cause }
    } else {
        HandOff::Local(message)
    }
}

/// A local preparation step refused the launch before custody. Upgrade only
/// an untyped local refusal: a boundary or resource fact keeps its own cause.
fn typed_preparation(
    policy: &provenant_records::policy::Policy,
    phase: &str,
    error: &RunError,
) -> HandOff {
    match typed_local(policy, phase, error) {
        HandOff::Local(message) => HandOff::TypedLocal {
            message,
            cause: CauseKind::PreparationRefused,
        },
        other => other,
    }
}

/// Classify a writer-lineage check under launch custody. Custody is a lease:
/// an unreadable predecessor or a foreign lineage is a typed preparation step
/// the operator can repair, never an authority boundary. A lapsed or shared
/// lease proceeds with a warning instead of reaching this classifier.
fn launch_lineage_refusal(policy: &provenant_records::policy::Policy, error: &RunError) -> HandOff {
    match error {
        // An unreadable predecessor or a foreign lineage is a typed operation
        // error: the operator repairs the input, not an authority boundary.
        RunError::Validation(_) | RunError::NotFound | RunError::WriterSourceMismatch { .. } => {
            HandOff::TypedLocal {
                message: format!("writer lineage: {error}"),
                cause: CauseKind::PreparationRefused,
            }
        }
        _ => typed_local(policy, "writer lineage", error),
    }
}

fn boundary_handoff(
    policy: &provenant_records::policy::Policy,
    code: &str,
    message: String,
    class: provenant_records::policy::Boundary,
) -> HandOff {
    let message = policy.boundary_error(
        code,
        provenant_records::policy::Facts::violation(&message),
        message,
    );
    HandOff::Boundary {
        message,
        class,
        cause: None,
    }
}

fn custody_local(
    policy: &provenant_records::policy::Policy,
    phase: &str,
    error: &custody::CustodyError,
) -> HandOff {
    let message = format!("{phase}: {error}");
    match error {
        custody::CustodyError::Fenced
        | custody::CustodyError::UnknownIdentity
        | custody::CustodyError::InvalidRecord
        | custody::CustodyError::Decode(_)
        | custody::CustodyError::HandoffUnknown(_)
        | custody::CustodyError::ProfileHandoffUnknown(_) => boundary_handoff(
            policy,
            "HAND_OFF_RUNSTORE_HAND_OFF_AUTHORITY",
            message,
            provenant_records::policy::Boundary::Authority,
        ),
        _ => HandOff::Local(message),
    }
}

fn custody_refusal(
    policy: &provenant_records::policy::Policy,
    e: crate::writer::WriterCustodyError,
    writer_path: Option<std::path::PathBuf>,
) -> HandOff {
    match e {
        crate::writer::WriterCustodyError::Admission(custody::CustodyError::Busy) => HandOff::Busy,
        crate::writer::WriterCustodyError::Admission(
            custody::CustodyError::ReservationRetained(error),
        ) => HandOff::Protected(format!("custody reservation: {error}")),
        crate::writer::WriterCustodyError::Admission(custody::CustodyError::ImportRetained {
            fence,
        }) => HandOff::RetainedImport {
            fence,
            worktree: writer_path.unwrap_or_default(),
        },
        crate::writer::WriterCustodyError::Admission(custody::CustodyError::Admission(error)) => {
            typed_local(policy, "custody", &RunError::Admission(error))
        }
        crate::writer::WriterCustodyError::Admission(error) => {
            custody_local(policy, "custody", &error)
        }
        crate::writer::WriterCustodyError::Withdrawal { admission, release } => HandOff::Protected(
            format!("custody admission: {admission}; custody withdrawal: {release}"),
        ),
    }
}

impl RunStore {
    #[expect(
        clippy::too_many_arguments,
        reason = "the requester is resolved once per run, not per attempt"
    )]
    pub(super) fn hand_off(
        &self,
        task: &TaskRequest,
        mut plan: PreparedLaunch,
        requester: ActorId,
        context: &dyn Fn(&AttemptRecord, ActorId) -> Result<Vec<u8>>,
        acquire_writer: &dyn Fn(
            provenant_os::fs::Directory,
            Scope,
            custody::WriterBinding,
        ) -> custody::Result<custody::CustodyLease>,
        record: &AttemptRecord,
        limits: &provenant_records::LaneLimits,
        call: &Request<'_>,
    ) -> std::result::Result<(), HandOff> {
        // Each failure names its phase, so the refusal says what was not ready.
        let local = |phase: &str, error: &dyn std::fmt::Display| {
            HandOff::Local(format!("{phase}: {error}"))
        };
        let id = record.attempt_id;
        let policy =
            crate::launch_policy(&self.writer_registry, &record.project_id.to_string(), task);
        let scope = Scope {
            attempt: id,
            generation: record.generation,
        };
        let directory = || {
            self.attempt_dir(id, false)
                .map_err(|e| typed_local(&policy, "attempt directory", &e))
        };
        let mut holder_context =
            context(record, requester).map_err(|e| typed_local(&policy, "launch context", &e))?;
        let reservation = PublicationReservation::prepare(
            directory()?,
            call.lock_budget(),
            call.cancel,
            call.clock,
        )
        .map_err(|e| custody_local(&policy, "publication reservation", &e))?;
        let writer = plan.confinement.as_mut().and_then(|c| c.writer.as_mut());
        if task.writer.as_ref().map(|w| w.worktree.as_path())
            != writer.as_ref().map(|w| w.worktree.path())
        {
            return Err(boundary_handoff(
                &policy,
                "HAND_OFF_RUNSTORE_HAND_OFF_AUTHORITY",
                "writer confinement: does not match the task".into(),
                provenant_records::policy::Boundary::Authority,
            ));
        }
        let writer_path = writer
            .as_ref()
            .map(|writer| writer.worktree.path().to_path_buf());
        let mut lease = match writer {
            Some(writer) => {
                let (directory, binding) = writer.custody.take().ok_or_else(|| {
                    boundary_handoff(
                        &policy,
                        "HAND_OFF_RUNSTORE_HAND_OFF_AUTHORITY",
                        "writer custody: missing".into(),
                        provenant_records::policy::Boundary::Authority,
                    )
                })?;
                self.acquire_writer_fenced(directory, scope, binding, acquire_writer, call)
            }
            // Readers take the same injected acquisition as writers, so a
            // fixture guardian and its reservation share one boot observer.
            None => acquire_writer(directory()?, scope, custody::WriterBinding::read_only())
                .map_err(crate::writer::WriterCustodyError::Admission),
        }
        .map_err(|error| custody_refusal(&policy, error, writer_path))?;
        // Simulate a lost guardian acknowledgement after custody was reserved.
        #[cfg(test)]
        if TEST_UNCERTAIN_HANDOFF.with(|fault| fault.replace(false)) {
            return Err(HandOff::Uncertain("injected lost acknowledgement".into()));
        }
        // Once custody is acquired, every local preparation failure must
        // withdraw it before fallback can consider another candidate.
        macro_rules! local_or_withdraw {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(error) => {
                        lease.withdraw_unlaunched().map_err(|release| {
                            let cause = match &error {
                                HandOff::Local(cause)
                                | HandOff::Boundary { message: cause, .. }
                                | HandOff::Resource { message: cause, .. }
                                | HandOff::TypedLocal { message: cause, .. } => cause.as_str(),
                                _ => "launch preparation failed",
                            };
                            HandOff::Protected(format!("{cause}; custody withdrawal: {release}"))
                        })?;
                        return Err(error);
                    }
                }
            };
        }
        // Admission initially verified this checkout before acquiring the
        // shared occupancy lease. Recheck its held inode afterwards so a
        // removal/recreation racing admission cannot transfer custody for the
        // replacement path.
        if let Some(writer) = plan
            .confinement
            .as_ref()
            .and_then(|plan| plan.writer.as_ref())
            && let Err(error) = writer.worktree.repo().revalidate_identity()
        {
            let error = RunError::Confinement(
                provenant_confinement::permissions::PermissionError::from(error),
            );
            local_or_withdraw!(Err::<(), _>(typed_local(
                &policy,
                "writer worktree identity",
                &error,
            )));
        }
        if let Some(expected) = task.access.shared_worktree.as_ref() {
            let actual = plan
                .confinement
                .as_ref()
                .and_then(|plan| plan.writer.as_ref())
                .and_then(|writer| {
                    provenant_confinement::worktrees::worktree_subject(writer.worktree.repo()).ok()
                });
            if actual.as_ref() != Some(expected) {
                local_or_withdraw!(Err::<(), _>(boundary_handoff(
                    &policy,
                    "HAND_OFF_RUNSTORE_HAND_OFF_GIT_ISOLATION",
                    "shared writer checkout differs from its owning lane's grant".into(),
                    provenant_records::policy::Boundary::OtherWork,
                )));
            }
        }
        #[cfg(test)]
        if let Some(error) = TEST_HANDOFF_FAILURE.with(|fault| fault.borrow_mut().take()) {
            local_or_withdraw!(Err::<(), _>(typed_local(
                &policy,
                "injected handoff",
                &error
            )));
        }
        if let Some(writer) = plan
            .confinement
            .as_ref()
            .and_then(|plan| plan.writer.as_ref())
            && let Err(error) =
                self.check_launch_writer_lineage(record, task, &writer.worktree, call)
        {
            let refusal = launch_lineage_refusal(&policy, &error);
            local_or_withdraw!(Err::<(), _>(refusal));
        }
        // Reconcile may have withdrawn this attempt before the lease existed.
        match self.record(id, call) {
            Ok(now)
                if now.revision == record.revision
                    && now.attempt_id == record.attempt_id
                    && now.key == record.key => {}
            Ok(_) => {
                local_or_withdraw!(Err::<(), _>(boundary_handoff(
                    &policy,
                    "HAND_OFF_RUNSTORE_HAND_OFF_AUTHORITY_2",
                    "attempt: changed before handoff".into(),
                    provenant_records::policy::Boundary::Authority,
                )));
            }
            Err(error) => {
                local_or_withdraw!(Err::<(), _>(typed_local(&policy, "attempt record", &error)));
            }
        }
        let setup_cancel = provenant_core::CancelToken::new();
        let _watch = CancelWatch::start(
            local_or_withdraw!(directory()),
            scope,
            &setup_cancel,
            call.cancel,
        );
        if let Some(deliver) = &task.deliver {
            let prepare = || -> Result<Vec<u8>> {
                let mut holder: HolderContext = decode(&holder_context)?;
                let writer = task
                    .writer
                    .as_ref()
                    .ok_or(RunError::Validation("delivery requires a writer"))?;
                let host = holder
                    .host_delivery
                    .take()
                    .ok_or(RunError::Validation("delivery lacks host context"))?;
                let host = host
                    .with_repo_facts(self.repo_facts())
                    .with_lane_access(
                        plan.route.lane_access.clone(),
                        plan.route
                            .sandbox
                            .as_ref()
                            .map(|sandbox| sandbox.effective)
                            .or(Some(false)),
                    )
                    .with_policy(policy.clone())
                    .cancellable(&setup_cancel)
                    .prepare(writer, deliver)?;
                host.seal_launch_binding(&self.attempt_dir(id, false)?, scope)?;
                holder.host_delivery = Some(host);
                holder.encode()
            };
            match prepare() {
                Ok(context) => holder_context = context,
                Err(error) => {
                    // A forwarded stop aborts a Git read during delivery
                    // preparation. That is a cancellation, not a refusal.
                    if setup_cancel.is_cancelled() {
                        local_or_withdraw!(Err::<(), _>(local("launch", &CANCELLED_BEFORE_LAUNCH)));
                    }
                    local_or_withdraw!(Err::<(), _>(typed_local(&policy, "delivery", &error)));
                }
            }
        }
        // Host stop publication is an overridable default granted only for an
        // open-network lane. Bind a second destination to the lane's own branch;
        // it must not replace an explicit delivery destination.
        let publish_granted = provenant_records::run::host_publishing_requested(
            task.access.network(task.writer.is_some()),
            &task.profile.knobs,
        );
        if publish_granted
            && let (Some(writer_request), Some(writer_launch)) = (
                task.writer.as_ref(),
                plan.confinement
                    .as_ref()
                    .and_then(|plan| plan.writer.as_ref()),
            )
        {
            let prepared = (|| -> Result<Vec<u8>> {
                let branch = writer_launch
                    .branch
                    .as_str()
                    .strip_prefix("refs/heads/")
                    .ok_or(RunError::Validation("writer needs a local branch"))?;
                let mut holder: HolderContext = decode(&holder_context)?;
                let state = self.context.state_root.as_path();
                let ports = provenant_config::PortTable::read_for(
                    Some(writer_request.project.as_path()),
                    state,
                )
                .map_err(|error| RunError::Input {
                    kind: crate::ErrorKind::Invalid,
                    message: error.to_string(),
                })?;
                let forge = crate::resolve_forge(state, &writer_request.project, &ports)?;
                let request = crate::HostDeliveryContext::destination(
                    crate::DeliveryMode::Push,
                    branch,
                    &forge,
                )?
                .ok_or(RunError::Validation("stop publication destination missing"))?;
                let host = holder.host_delivery.take().unwrap_or_else(|| {
                    crate::HostDeliveryContext::capture()
                        .with_repo_facts(self.repo_facts())
                        .with_host_state(self.context.state_root.as_path())
                });
                let host = host
                    .with_lane_access(
                        plan.route.lane_access.clone(),
                        plan.route
                            .sandbox
                            .as_ref()
                            .map(|sandbox| sandbox.effective)
                            .or(Some(false)),
                    )
                    .with_policy(policy.clone())
                    .with_forge(&forge)
                    .prepare_stop_publish(writer_request, &request)?;
                host.seal_stop_publish_binding(&self.attempt_dir(id, false)?, scope)?;
                holder.host_delivery = Some(host);
                holder.encode()
            })();
            match prepared {
                Ok(context) => holder_context = context,
                Err(error) => {
                    use provenant_records::warning::{STOP_PUBLICATION_UNAVAILABLE, Warning, warn};
                    // Spec: docs/specs/cli.md#warnings-are-typed-values
                    warn(Warning::new(
                        STOP_PUBLICATION_UNAVAILABLE,
                        format!("stop publication is unavailable: {error}"),
                        provenant_records::warning::detected_source(STOP_PUBLICATION_UNAVAILABLE),
                    ));
                }
            }
        }
        // A cancel that lands during preparation must reach this launcher, or
        // it keeps waiting on locks while holding the writer.
        let cancel_requested =
            || directory().map(|attempt| crate::store::cancel_requested(&attempt, scope));
        if local_or_withdraw!(cancel_requested()) {
            local_or_withdraw!(Err::<(), _>(local("launch", &CANCELLED_BEFORE_LAUNCH)));
        }
        let mut profile_file = None;
        if let Some(confinement) = &mut plan.confinement {
            let prepared =
                confinement.prepare_git(&setup_cancel, &policy, plan.route.lane_access.as_ref());
            if let Err(error) = prepared {
                lease.withdraw_unlaunched().map_err(|release| {
                    HandOff::Protected(format!("Git setup: {error}; custody withdrawal: {release}"))
                })?;
                // A stop forwarded into the setup token aborts a fetch or other
                // Git read. That is a cancellation, not a failed preparation.
                if setup_cancel.is_cancelled() {
                    return Err(local("launch", &CANCELLED_BEFORE_LAUNCH));
                }
                return Err(typed_preparation(&policy, "Git setup", &error));
            }
            // Create the host-derived data roots while occupancy is held, before
            // shared Git state is initialised and permission anchors are captured.
            if let Err(error) = confinement.prepare_writer_directories() {
                local_or_withdraw!(Err::<(), _>(typed_local(
                    &policy,
                    "writer directories",
                    &error
                )));
            }
            // Git setup has finished; the lane takes the host's Cargo home and
            // source policy.
            confinement.prepare_cargo_environment(&mut plan.environment);
            if setup_cancel.is_cancelled() || local_or_withdraw!(cancel_requested()) {
                local_or_withdraw!(Err::<(), _>(local("launch", &CANCELLED_BEFORE_LAUNCH)));
            }
            let writer_attempt = local_or_withdraw!(directory());
            if let Some(writer) = &confinement.writer {
                local_or_withdraw!(
                    crate::objects::prepare_bound(
                        &local_or_withdraw!(
                            provenant_os::git::git_executable()
                                .ok_or_else(|| local("Git", &RunError::GitUnavailable))
                        ),
                        writer.worktree.repo(),
                        &writer_attempt,
                        &confinement.plan.permissions().scratch.path,
                        writer.branch.as_str(),
                        writer.base,
                    )
                    .map_err(|error| typed_local(
                        &policy,
                        "lane Git objects",
                        &error
                    ))
                );
                let candidate = local_or_withdraw!(
                    confinement
                        .plan
                        .permissions()
                        .scratch
                        .path
                        .file_name()
                        .and_then(std::ffi::OsStr::to_str)
                        .ok_or_else(|| local(
                            "private Git index",
                            &RunError::Validation("candidate identity missing")
                        ))
                );
                local_or_withdraw!(
                    provenant_supervisor::custody::register_attempt_index(
                        lease.lock_directory(),
                        scope,
                        &writer_attempt,
                        candidate,
                        writer.branch.as_str(),
                    )
                    .map_err(|error| local("private Git index", &error))
                );
                local_or_withdraw!(
                    writer
                        .snapshot(
                            self.context.state_root.as_path(),
                            &writer_attempt,
                            scope,
                            &policy,
                        )
                        .map_err(|error| typed_local(&policy, "lane Git objects", &error))
                );
            }
            if confinement.backend.is_some() {
                match confinement.command(&plan.argv, &id) {
                    Ok(command) => {
                        plan.argv = command.argv;
                        profile_file = Some(command.profile);
                    }
                    Err(error) => {
                        local_or_withdraw!(Err::<(), _>(typed_local(
                            &policy,
                            "confinement command",
                            &error
                        )));
                    }
                }
            }
        }
        strip_hosted_credentials(
            &mut plan.environment,
            plan.route
                .lane_access
                .as_ref()
                .map_or(provenant_records::LaneAccess::Host, |receipt| {
                    receipt.access
                }),
        );
        // Route records name models as `adapter/model`; prefix only a
        // provider-native one (which may itself contain `/`).
        let provider = plan.route.provider.as_deref().unwrap_or_default();
        let model = plan.route.model.as_deref().unwrap_or_default();
        let route = match model.strip_prefix(provider) {
            Some(rest) if rest.starts_with('/') => model.to_owned(),
            _ => format!("{provider}/{model}"),
        };
        let lane_ports = plan
            .confinement
            .as_ref()
            .filter(|c| c.writer.is_some())
            .and_then(|c| lane_port_plan_or_warn(&c.state_root, &policy));
        let resource_sample_interval =
            process_tree_interval(self.context.state_root.as_path(), &plan.cwd, &policy);
        let key = record.key.clone();
        let command = ProviderCommand {
            publication_values: provenant_os::exec::SecretValues(local_or_withdraw!(
                provenant_redact::ambient_values()
                    .map_err(|error| local("capture credential values", &error))
            )),
            policy: policy.clone(),
            profile_file,
            lane_ports,
            resource_sample_interval,
            resolved_route: route,
            permission_plan_digest: task.authority_digest,
            key,
            requester,
            // An adapter declares the environment variables its guardian needs;
            // the guardian otherwise starts with an empty environment and no
            // Registry home. Retain the absolute path selected at launch.
            config_environment: provenant_records::AdapterSpec::get(provider).map_or_else(
                Vec::new,
                |s| {
                    s.launch
                        .config_environment
                        .iter()
                        .map(|v| (*v).into())
                        .collect()
                },
            ),
            argv: plan.argv,
            environment: plan.environment,
            cwd: plan.cwd,
            stdin: plan.stdin,
            secret_input: plan.secret_input,
            holder_context,
            priority: local_or_withdraw!(
                record
                    .requested_priority
                    .ok_or_else(|| local("lane priority", &"missing"))
            ),
        };
        let mut capture = capture_plan(task, limits);
        capture.retained_custody_ms =
            retained_custody_ms(self.context.state_root.as_path(), &policy);
        if local_or_withdraw!(cancel_requested()) {
            local_or_withdraw!(Err::<(), _>(local("launch", &CANCELLED_BEFORE_LAUNCH)));
        }
        // Simulate a cancel landing after the last check, inside custody.
        #[cfg(test)]
        if TEST_CANCEL_INSIDE_LAUNCH.with(|fault| fault.replace(false)) {
            call.cancel.cancel();
        }
        #[cfg(test)]
        if TEST_OBSTRUCT_EXIT.with(|fault| fault.replace(false)) {
            let exit = local_or_withdraw!(
                reservation
                    .directory()
                    .current_path()
                    .map_err(|error| local("test exit obstruction", &error))
            )
            .join("process-exit.json");
            local_or_withdraw!(
                std::fs::create_dir(exit).map_err(|error| local("test exit obstruction", &error))
            );
        }
        let launched = custody::launch(
            OwnedLaunch {
                command,
                lease: &mut lease,
                handshake: call.handshake_budget(),
                cancel: call.cancel,
                clock: call.clock,
            },
            capture,
            reservation,
        );
        if let Err(failure) = launched {
            let phase = lease.phase();
            // A never-spawned launch owes its exit before custody is withdrawn.
            // The publication is idempotent; while it stays unrecorded the
            // attempt keeps protected custody, never a withdrawal that would
            // terminalise it without its exit, and reconcile settles it later.
            if phase == custody::LaunchPhase::NeverSpawned
                && let Err(unrecorded) = failure
                    .retry_exit_publication()
                    .and_then(|publication| publication.require_durable().map_err(Into::into))
            {
                return Err(HandOff::Protected(format!(
                    "{}; never-spawned exit unrecorded: {unrecorded}; custody retained",
                    never_spawned_cause(&failure.error)
                )));
            }
            match launch_failure(&policy, &failure.error, phase) {
                uncertain @ HandOff::Uncertain(_) => return Err(uncertain),
                refused => local_or_withdraw!(Err::<(), _>(refused)),
            }
        }
        Ok(())
    }
}

/// A launch failure is uncertain only once a guardian may hold custody.
/// Before that no guardian was contacted: the failure is a local refusal
/// under its own cause and the caller withdraws the lease, instead of fencing
/// an attempt for a receipt that never comes. A never-spawned launch is such
/// a refusal: its exit is recorded as evidence and its reservation withdrawn,
/// so the attempt settles here rather than as `LAUNCH_UNKNOWN`. A host that
/// cannot hold provider custody keeps its typed cause.
fn launch_failure(
    policy: &provenant_records::policy::Policy,
    error: &custody::CustodyError,
    phase: custody::LaunchPhase,
) -> HandOff {
    use custody::LaunchPhase;
    match (phase, error) {
        (_, custody::CustodyError::UnsupportedPlatform) => HandOff::TypedLocal {
            message: format!("provider custody: {error}"),
            cause: CauseKind::UnsupportedPlatform,
        },
        (LaunchPhase::Unlaunched, _) => custody_local(policy, "provider custody", error),
        (LaunchPhase::NeverSpawned, _) => HandOff::Local(never_spawned_cause(error)),
        (LaunchPhase::HandedOff, _) => HandOff::Uncertain(error.to_string()),
    }
}

/// The cause a never-spawned launch settles under.
fn never_spawned_cause(error: &custody::CustodyError) -> String {
    match error {
        custody::CustodyError::Cancelled => format!("launch: {CANCELLED_BEFORE_LAUNCH}"),
        _ => format!("provider custody: {error}; the provider never spawned"),
    }
}

/// The marker carried in a refusal when the launcher saw a cancel request.
pub(super) const CANCELLED_BEFORE_LAUNCH: &str = "cancelled before launch";

/// Forwards a sealed cancel request, or the caller's own cancellation, to the
/// token that bounds launch preparation, so a lane waiting on a setup lock
/// stops as soon as `cancel` is called.
struct CancelWatch {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn forward_stop_request(
    attempt: &provenant_os::fs::Directory,
    scope: Scope,
    target: &provenant_core::CancelToken,
    caller: &provenant_core::CancelToken,
    done: &std::sync::atomic::AtomicBool,
    pause: &dyn provenant_core::Pause,
) {
    use std::sync::atomic::Ordering;
    loop {
        if done.load(Ordering::Acquire) {
            return;
        }
        if caller.is_cancelled() || crate::store::cancel_requested(attempt, scope) {
            target.cancel();
            return;
        }
        pause.wait(
            provenant_core::DurationMicros::from_micros(100_000),
            &provenant_core::CancelToken::new(),
        );
    }
}

impl CancelWatch {
    fn start(
        attempt: provenant_os::fs::Directory,
        scope: Scope,
        target: &provenant_core::CancelToken,
        caller: &provenant_core::CancelToken,
    ) -> Self {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop, target, caller) = (done.clone(), target.clone(), caller.clone());
        let thread = std::thread::Builder::new()
            .name("cancel-watch".into())
            .spawn(move || {
                forward_stop_request(
                    &attempt,
                    scope,
                    &target,
                    &caller,
                    &stop,
                    &provenant_core::ThreadPause,
                );
            })
            .ok();
        Self { done, thread }
    }
}

impl Drop for CancelWatch {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Isolated lanes strip hosted-cloud and third-party credentials. Cross-host
/// and ungranted-provider credential boundaries are enforced at that crossing.
/// `GH_TOKEN` remains available to publishing lanes.
pub(crate) fn strip_hosted_credentials(
    environment: &mut Vec<(OsString, OsString)>,
    access: provenant_records::LaneAccess,
) {
    if access.is_isolated() {
        environment.retain(|(name, _)| !hosted_credential(name));
    }
}

fn hosted_credential(name: &std::ffi::OsStr) -> bool {
    const PREFIXES: [&str; 10] = [
        "AWS_",
        "CLOUDSDK_",
        "TF_VAR_",
        "NEON_",
        "CLOUDFLARE_",
        "CF_API_",
        "AZURE_",
        "ARM_CLIENT_",
        "DIGITALOCEAN_",
        "HCLOUD_",
    ];
    const NAMES: [&str; 7] = [
        "GITHUB_TOKEN",
        "HF_TOKEN",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_OAUTH_ACCESS_TOKEN",
        "VAULT_TOKEN",
        "NPM_TOKEN",
        "PGPASSWORD",
    ];
    const SUFFIXES: [&str; 8] = [
        "_API_KEY",
        "_PASSWORD",
        "_API_TOKEN",
        "_ACCESS_KEY",
        "_ACCESS_TOKEN",
        "_AUTH_TOKEN",
        "_SECRET",
        "_SECRET_KEY",
    ];
    let Some(name) = name.to_str() else {
        return false;
    };
    let upper = name.to_ascii_uppercase();
    upper != "GH_TOKEN"
        && (PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
            || NAMES.contains(&upper.as_str())
            || SUFFIXES.iter().any(|suffix| upper.ends_with(suffix)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn hosted_credentials_are_stripped_and_the_lane_keeps_its_own_environment() {
        let cases = [
            ("AWS_ACCESS_KEY_ID", true),
            ("AWS_PROFILE", true),
            ("NEON_API_KEY", true),
            ("CLOUDFLARE_API_TOKEN", true),
            ("CF_API_TOKEN", true),
            ("ANTHROPIC_API_KEY", true),
            ("OPENAI_API_KEY", true),
            ("STRIPE_SECRET_KEY", true),
            ("GOOGLE_APPLICATION_CREDENTIALS", true),
            ("PGPASSWORD", true),
            ("REDIS_PASSWORD", true),
            ("GITHUB_TOKEN", true),
            ("HF_TOKEN", true),
            ("TF_VAR_db_password", true),
            ("CLOUDSDK_AUTH_ACCESS_TOKEN_FILE", true),
            ("aws_secret_access_key", true),
            ("GH_TOKEN", false),
            ("HOME", false),
            ("PATH", false),
            ("TMPDIR", false),
            ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", false),
            ("PROVENANT_SANDBOX", false),
            ("SCCACHE_DIR", false),
        ];
        for (name, expected) in cases {
            assert_eq!(
                super::hosted_credential(std::ffi::OsStr::new(name)),
                expected
            );
        }
        let mut environment: Vec<(std::ffi::OsString, std::ffi::OsString)> = cases
            .iter()
            .map(|(name, _)| ((*name).into(), format!("value:{name}").into()))
            .collect();
        let original = environment.clone();
        super::strip_hosted_credentials(&mut environment, provenant_records::LaneAccess::Host);
        assert_eq!(environment, original);
        super::strip_hosted_credentials(&mut environment, provenant_records::LaneAccess::Isolated);
        for (name, value) in original {
            let retained = environment.iter().find(|(key, _)| key == &name);
            if super::hosted_credential(&name) {
                assert!(retained.is_none());
            } else {
                assert_eq!(retained.map(|(_, value)| value), Some(&value));
            }
        }
        assert!(
            environment
                .iter()
                .all(|(name, _)| !super::hosted_credential(name))
        );
    }

    use super::*;
    use crate::tests::{call, clock, context, input, route};
    use provenant_core::CancelToken;

    fn test_policy() -> provenant_records::policy::Policy {
        provenant_records::policy::Policy::default()
    }

    /// The Git-setup refusal reaches hand_off as a RunError::Input produced by
    /// the production ForgeContextError conversion. Its typed classification
    /// must be chosen here, not inferred later from the host's message (#3931).
    #[test]
    fn git_setup_input_is_classified_as_a_typed_preparation_refusal() {
        let error = RunError::from(provenant_config::ForgeContextError::NoRemote {
            remotes: vec!["origin".into(), "pr".into()],
            close: vec!["origin".into()],
        });
        let HandOff::TypedLocal { cause, message } =
            super::typed_preparation(&test_policy(), "Git setup", &error)
        else {
            panic!("expected a typed local preparation refusal");
        };
        assert_eq!(cause, CauseKind::PreparationRefused);
        assert!(
            message.starts_with("Git setup: no Git remote is declared"),
            "{message}"
        );
        // A hard boundary fact keeps its own cause: only an untyped local
        // refusal is upgraded to a preparation refusal.
        let boundary = RunError::Input {
            kind: crate::ErrorKind::WriterProjectMismatch,
            message: "writer project mismatch".into(),
        };
        assert!(matches!(
            super::typed_preparation(&test_policy(), "Git setup", &boundary),
            HandOff::Boundary { .. }
        ));
    }

    /// A writer-lineage mismatch under launch custody is a typed preparation
    /// refusal whose note names the step to repair, not an authority boundary
    /// whose remedy sends the operator to reconcile a successful attempt (#3987).
    #[test]
    fn writer_lineage_is_a_typed_preparation_refusal() {
        let refusal = super::launch_lineage_refusal(
            &test_policy(),
            &RunError::Validation("graph predecessor writer or source"),
        );
        let HandOff::TypedLocal { cause, message } = refusal else {
            panic!("writer lineage was not a typed local preparation refusal");
        };
        assert_eq!(cause, CauseKind::PreparationRefused);
        assert_eq!(
            message,
            "writer lineage: invalid run record: graph predecessor writer or source"
        );
        let (failure, note) = crate::launch::handoff_preparation(
            &HandOff::TypedLocal {
                message: message.clone(),
                cause,
            },
            &format!("launch preparation failed: {message}"),
        );
        assert_eq!(
            failure,
            Some(provenant_records::run::PreparationFailure::GitSetup)
        );
        let note = note.expect("missing preparation note");
        assert!(note.contains("retained writer worktree"), "{note}");
        assert!(!note.contains("provenant reconcile"), "{note}");

        // A live lease is shared, not seized: the lineage classifier never
        // turns it into an authority boundary.
        assert!(!matches!(
            super::launch_lineage_refusal(&test_policy(), &RunError::Nonterminal),
            HandOff::Boundary { .. }
        ));
    }

    #[test]
    fn custody_refusals_distinguish_authority_from_operational_failures() {
        use crate::writer::WriterCustodyError;
        use provenant_records::policy::Boundary;
        for error in [
            custody::CustodyError::Fenced,
            custody::CustodyError::UnknownIdentity,
            custody::CustodyError::InvalidRecord,
            custody::CustodyError::HandoffUnknown("fixture".into()),
        ] {
            assert!(matches!(
                custody_local(&test_policy(), "publication reservation", &error),
                HandOff::Boundary {
                    class: Boundary::Authority,
                    ..
                }
            ));
            assert!(matches!(
                custody_refusal(&test_policy(), WriterCustodyError::Admission(error), None),
                HandOff::Boundary {
                    class: Boundary::Authority,
                    ..
                }
            ));
        }
        assert!(matches!(
            custody_refusal(
                &test_policy(),
                WriterCustodyError::Admission(custody::CustodyError::Busy),
                None
            ),
            HandOff::Busy
        ));
        assert!(matches!(
            custody_refusal(
                &test_policy(),
                WriterCustodyError::Admission(custody::CustodyError::Cancelled),
                None
            ),
            HandOff::Local(_)
        ));
    }

    #[test]
    fn existing_launch_evidence_refuses_publication_with_authority_boundary()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(temp.path().join("launch.json"), b"fixture")?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let directory = provenant_os::fs::Directory::open_anchor(temp.path())?;
        let error = match PublicationReservation::prepare(
            directory,
            call.lock_budget(),
            call.cancel,
            call.clock,
        ) {
            Ok(_) => panic!("existing launch evidence must fence publication"),
            Err(error) => error,
        };
        assert!(matches!(error, custody::CustodyError::Fenced));
        assert!(matches!(
            custody_local(&test_policy(), "publication reservation", &error),
            HandOff::Boundary {
                class: provenant_records::policy::Boundary::Authority,
                ..
            }
        ));
        Ok(())
    }

    // Spec: docs/specs/run-launch.md#admission-and-custody
    #[test]
    fn only_a_possible_handoff_makes_a_launch_failure_uncertain() {
        use custody::LaunchPhase::{HandedOff, NeverSpawned, Unlaunched};
        let policy = test_policy();
        for phase in [Unlaunched, NeverSpawned, HandedOff] {
            assert!(matches!(
                launch_failure(&policy, &custody::CustodyError::UnsupportedPlatform, phase),
                HandOff::TypedLocal {
                    cause: CauseKind::UnsupportedPlatform,
                    ..
                }
            ));
        }
        for error in [
            custody::CustodyError::HandoffUnknown("fixture".into()),
            custody::CustodyError::ProfileHandoffUnknown("fixture".into()),
            custody::CustodyError::Timeout,
            custody::CustodyError::InvalidRecord,
        ] {
            assert!(
                matches!(
                    launch_failure(&policy, &error, HandedOff),
                    HandOff::Uncertain(_)
                ),
                "{error}"
            );
            // Before the lease records a handoff no guardian was contacted:
            // the refusal is local, keeps its cause and can be withdrawn.
            let refused = launch_failure(&policy, &error, Unlaunched);
            assert!(!matches!(refused, HandOff::Uncertain(_)), "{error}");
            let (HandOff::Local(message) | HandOff::Boundary { message, .. }) = refused else {
                panic!("{error}: unexpected refusal kind");
            };
            assert!(message.contains(&error.to_string()), "{message}");
        }
        assert!(matches!(
            launch_failure(
                &policy,
                &custody::CustodyError::Io(std::io::Error::other("fixture")),
                Unlaunched,
            ),
            HandOff::Local(_)
        ));
        // A never-spawned launch whose exit is recorded is a local refusal
        // under its own cause. One whose exit is unrecorded never reaches this
        // classification: it keeps protected custody (never_spawned_tests).
        let plan = custody::CustodyError::CapturePlan {
            field: "wall_ms",
            value: 0,
            bound: "1..=86400000".into(),
        };
        for (error, expected) in [
            (&plan, "capture plan wall_ms is 0"),
            (&custody::CustodyError::Cancelled, CANCELLED_BEFORE_LAUNCH),
        ] {
            let HandOff::Local(message) = launch_failure(&policy, error, NeverSpawned) else {
                panic!("{error}: a never-spawned launch must refuse locally");
            };
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn typed_handoff_preserves_boundary_and_terminal_cause() {
        use provenant_confinement::permissions::{AvailabilityReason, PermissionError};
        use provenant_records::policy::Boundary;
        let error = RunError::Confinement(PermissionError::BackendNotAvailable(
            AvailabilityReason::UnsupportedPlatform,
        ));
        assert!(matches!(
            typed_local(&test_policy(), "confinement command", &error),
            HandOff::Boundary {
                class: Boundary::Authority,
                cause: Some(CauseKind::UnsupportedPlatform),
                ..
            }
        ));
        assert!(matches!(
            typed_local(&test_policy(), "Git", &RunError::GitUnavailable),
            HandOff::Local(_)
        ));
        let credential = RunError::Confinement(PermissionError::CredentialRoot);
        assert!(matches!(
            typed_local(&test_policy(), "Git setup", &credential),
            HandOff::Boundary {
                class: Boundary::Credentials,
                cause: None,
                ..
            }
        ));
        // Spec: docs/specs/routing.md#accounts-and-credentials
        for safety in [
            crate::HelperSafety::UnsupportedSshCommand,
            crate::HelperSafety::OpaqueShellCommand,
            crate::HelperSafety::NonPlainExecutable,
            crate::HelperSafety::LaneLocalPath,
            crate::HelperSafety::Unavailable,
        ] {
            let error = RunError::DeliveryPrepare {
                step: crate::DeliveryPrepareStep::CredentialHelper,
                refusal: Some(crate::DeliveryPrepareRefusal::CredentialHelper(safety)),
                reason: "fixture helper refusal".into(),
            };
            let handoff = typed_local(&test_policy(), "delivery", &error);
            if safety == crate::HelperSafety::Unavailable {
                assert!(matches!(
                    handoff,
                    HandOff::TypedLocal {
                        cause: CauseKind::DeliveryPrepareCredentialHelper,
                        ..
                    }
                ));
            } else {
                assert!(matches!(
                    handoff,
                    HandOff::Boundary {
                        class: Boundary::Credentials,
                        cause: Some(CauseKind::DeliveryPrepareCredentialHelper),
                        ..
                    }
                ));
            }
        }
        let retained = RunError::RetainedWriterImport {
            fence: Box::new(custody::PendingImport {
                scope: provenant_records::custody::Scope {
                    attempt: provenant_core::AttemptId::from_bytes([4; 16]),
                    generation: 1,
                },
                fence: "/tmp/custody/reservation.json".into(),
                lane: provenant_records::WorkKey::new(
                    provenant_core::ProjectId::from_bytes([1; 16]),
                    "build",
                    "writer",
                    1,
                )
                .expect("key"),
            }),
            worktree: "/tmp/writer".into(),
        };
        assert!(matches!(
            typed_local(&test_policy(), "lane Git objects", &retained),
            HandOff::Boundary {
                class: Boundary::OtherWork,
                cause: None,
                ..
            }
        ));
        assert!(matches!(
            typed_local(
                &test_policy(),
                "lane Git objects",
                &RunError::WriterHeadNotLaneBranch
            ),
            HandOff::Boundary {
                class: Boundary::OtherWork,
                cause: None,
                ..
            }
        ));
    }

    #[test]
    fn writer_plan_mismatch_is_an_authority_refusal()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let record = store.record(request.attempt_id, &call)?;
        let mut task = request.request.task.clone();
        task.writer = Some(provenant_records::run::WriterRequest {
            extra: Default::default(),
            custody_project: Some(crate::tests::writer_project()),
            project: temp.path().into(),
            worktree: temp.path().join("writer"),
        });
        let plan = PreparedLaunch {
            limits: Default::default(),
            continuation_expectation: None,
            argv: vec!["fixture".into()],
            environment: Vec::new(),
            stdin: Vec::new(),
            secret_input: None,
            cwd: temp.path().into(),
            route: route(),
            skipped_routes: Vec::new(),
            observed_head: None,
            repository: None,
            confinement: None,
        };
        let result = store.hand_off(
            &task,
            plan,
            provenant_core::ActorId::from_bytes([2; 16]),
            &|_, _| Ok(Vec::new()),
            &|_, _, _| panic!("must not acquire custody"),
            &record,
            &crate::limits::deadline_only(60),
            &call,
        );
        assert!(
            matches!(result, Err(HandOff::Boundary { message, class: provenant_records::policy::Boundary::Authority, .. }) if message.contains("writer confinement"))
        );
        Ok(())
    }

    #[test]
    fn cancel_watch_forwards_a_stop_request_to_setup()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let id = request.attempt_id;
        store.mark_starting(
            &store.record(id, &call)?,
            &route(),
            &[],
            &Default::default(),
            None,
            &call,
        )?;
        let record = store.record(id, &call)?;
        let scope = RunStore::scope(&record);
        let directory = store.attempt_dir(id, false)?;
        let setup = CancelToken::new();
        struct RequestStopOnPause<'a> {
            directory: &'a provenant_os::fs::Directory,
            scope: Scope,
            setup: &'a CancelToken,
        }
        impl provenant_core::Pause for RequestStopOnPause<'_> {
            fn wait(&self, _: provenant_core::DurationMicros, _: &CancelToken) {
                assert!(!self.setup.is_cancelled());
                custody::request_stop(
                    self.directory.try_clone().expect("attempt directory"),
                    self.scope,
                    provenant_core::ActorId::from_bytes([2; 16]),
                    provenant_supervisor::machine::StopReason::ExplicitCancellation,
                )
                .expect("stop request");
            }
        }
        forward_stop_request(
            &directory,
            scope,
            &setup,
            &cancel,
            &std::sync::atomic::AtomicBool::new(false),
            &RequestStopOnPause {
                directory: &directory,
                scope,
                setup: &setup,
            },
        );
        assert!(setup.is_cancelled());
        assert!(
            !cancel.is_cancelled(),
            "the caller's own token is untouched"
        );
        Ok(())
    }

    #[test]
    fn missing_priority_withdraws_acquired_custody()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let id = request.attempt_id;
        store.mark_starting(
            &store.record(id, &call)?,
            &route(),
            &[],
            &Default::default(),
            None,
            &call,
        )?;
        let record = store.claim(id, &clock, &call)?.ok_or("claim")?;
        assert!(record.requested_priority.is_none());
        let plan = || PreparedLaunch {
            limits: Default::default(),
            continuation_expectation: None,
            argv: vec!["fixture".into()],
            environment: Vec::new(),
            stdin: Vec::new(),
            secret_input: None,
            cwd: temp.path().into(),
            route: route(),
            skipped_routes: Vec::new(),
            observed_head: None,
            repository: None,
            confinement: None,
        };
        let acquire = |directory, scope, binding| {
            custody::acquire_writer(
                directory,
                scope,
                binding,
                call.lock_budget(),
                call.cancel,
                call.clock,
            )
        };
        let result = store.hand_off(
            &request.request.task,
            plan(),
            provenant_core::ActorId::from_bytes([2; 16]),
            &|_, _| Ok(Vec::new()),
            &acquire,
            &record,
            &crate::limits::deadline_only(60),
            &call,
        );
        match result {
            Err(HandOff::Local(reason)) => assert!(reason.contains("lane priority"), "{reason}"),
            Err(HandOff::Boundary { message, class, .. }) => {
                panic!("unexpected {class:?} boundary: {message}")
            }
            Err(HandOff::Resource { message, fact }) => {
                panic!("unexpected resource refusal {fact:?}: {message}")
            }
            Err(HandOff::TypedLocal { message, cause }) => {
                panic!("unexpected typed refusal {cause:?}: {message}")
            }
            Err(HandOff::Busy) => panic!("custody busy"),
            Err(HandOff::RetainedImport { .. }) => {
                panic!("unexpected refusal")
            }
            Err(HandOff::Uncertain(reason)) => panic!("uncertain: {reason}"),
            Err(HandOff::Protected(reason)) => panic!("protected: {reason}"),
            Ok(()) => panic!("unexpected launch"),
        }
        let directory = store.attempt_dir(record.attempt_id, false)?;
        let lease = custody::acquire_reader(
            directory,
            RunStore::scope(&record),
            call.lock_budget(),
            call.cancel,
            call.clock,
        )?;
        lease.withdraw_unlaunched()?;
        // Each handoff reserves a fresh publication file; these calls exercise
        // separate failure paths against the same attempt fixture.
        store
            .attempt_dir(id, false)?
            .unlink(std::ffi::OsStr::new("reserve"))?;
        // Spec: docs/specs/run-launch.md#admission-and-custody
        // Even after occupancy is acquired, a grant cannot migrate to a
        // different (or missing) checkout. Refusal withdraws this exact scope.
        let mut shared = request.request.task.clone();
        shared.access.shared_worktree = Some(provenant_records::custody::Subject::worktree(
            temp.path().to_str().ok_or("path")?,
            "other-incarnation",
        ));
        let result = store.hand_off(
            &shared,
            plan(),
            provenant_core::ActorId::from_bytes([2; 16]),
            &|_, _| Ok(Vec::new()),
            &acquire,
            &record,
            &crate::limits::deadline_only(60),
            &call,
        );
        assert!(
            matches!(
                result,
                Err(HandOff::Boundary {
                    class: provenant_records::policy::Boundary::OtherWork,
                    ..
                })
            ),
            "a shared grant without its held checkout must refuse before launch"
        );
        let directory = store.attempt_dir(id, false)?;
        custody::acquire_reader(
            directory,
            RunStore::scope(&record),
            call.lock_budget(),
            call.cancel,
            call.clock,
        )?
        .withdraw_unlaunched()?;
        store
            .attempt_dir(id, false)?
            .unlink(std::ffi::OsStr::new("reserve"))?;
        let result = store.hand_off(
            &request.request.task,
            plan(),
            provenant_core::ActorId::from_bytes([2; 16]),
            &|_, _| Ok(Vec::new()),
            &|_, _, _| Err(custody::CustodyError::ReservationRetained("fixture".into())),
            &record,
            &crate::limits::deadline_only(60),
            &call,
        );
        match result {
            Err(HandOff::Protected(reason)) => assert!(reason.contains("fixture"), "{reason}"),
            Err(HandOff::Uncertain(reason)) => panic!("uncertain: {reason}"),
            Err(HandOff::Local(reason)) => panic!("local: {reason}"),
            Err(HandOff::Boundary { message, class, .. }) => {
                panic!("unexpected {class:?} boundary: {message}")
            }
            Err(HandOff::Resource { message, fact }) => {
                panic!("unexpected resource refusal {fact:?}: {message}")
            }
            Err(HandOff::TypedLocal { message, cause }) => {
                panic!("unexpected typed refusal {cause:?}: {message}")
            }
            Err(HandOff::Busy) => panic!("busy"),
            Err(HandOff::RetainedImport { .. }) => {
                panic!("unexpected refusal")
            }
            Ok(()) => panic!("unexpected launch"),
        }
        store
            .attempt_dir(id, false)?
            .unlink(std::ffi::OsStr::new("reserve"))?;
        let result = store.hand_off(
            &request.request.task,
            plan(),
            provenant_core::ActorId::from_bytes([2; 16]),
            &|_, _| Ok(Vec::new()),
            &|directory, scope, binding| {
                let slot = directory.try_clone()?;
                let lease = acquire(directory, scope, binding)?;
                let evidence =
                    slot.open_directory(std::ffi::OsStr::new(&scope.attempt.to_string()))?;
                evidence.unlink(std::ffi::OsStr::new("settlement.json"))?;
                evidence.mkdir(std::ffi::OsStr::new("settlement.json"), 0o700)?;
                Ok(lease)
            },
            &record,
            &crate::limits::deadline_only(60),
            &call,
        );
        match result {
            Err(HandOff::Protected(reason)) => {
                assert!(reason.contains("lane priority") && reason.contains("custody withdrawal"))
            }
            Err(HandOff::Uncertain(reason)) => panic!("uncertain: {reason}"),
            Err(HandOff::Local(reason)) => panic!("local: {reason}"),
            Err(HandOff::Boundary { message, class, .. }) => {
                panic!("unexpected {class:?} boundary: {message}")
            }
            Err(HandOff::Resource { message, fact }) => {
                panic!("unexpected resource refusal {fact:?}: {message}")
            }
            Err(HandOff::TypedLocal { message, cause }) => {
                panic!("unexpected typed refusal {cause:?}: {message}")
            }
            Err(HandOff::Busy) => panic!("busy"),
            Err(HandOff::RetainedImport { .. }) => {
                panic!("unexpected refusal")
            }
            Ok(()) => panic!("unexpected launch"),
        }
        assert!(custody::reservation_present(
            &store.attempt_dir(id, false)?,
            RunStore::scope(&record),
        )?);
        Ok(())
    }

    #[test]
    fn uncertain_handoff_retains_attempt_route_and_does_not_launch_again()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let acquisitions = std::cell::Cell::new(0);
        let acquire = |directory, scope, binding| {
            acquisitions.set(acquisitions.get() + 1);
            custody::acquire_writer(
                directory,
                scope,
                binding,
                call.lock_budget(),
                call.cancel,
                call.clock,
            )
        };
        TEST_UNCERTAIN_HANDOFF.with(|fault| fault.set(true));
        let start = || {
            store.start_inner(
                request.attempt_id,
                &crate::dispatch_tests::Ready,
                &|_, _| Ok(Vec::new()),
                &acquire,
                None,
                &call,
            )
        };
        assert!(
            matches!(start()?.as_slice(), [Started::Unknown { attempt, error }] if *attempt == request.attempt_id && error.contains("lost acknowledgement"))
        );
        let operation = store
            .operation(&request.operation_id, &call)?
            .ok_or("operation")?;
        assert_eq!(operation.state, OperationState::LaunchUnknown);
        assert!(
            operation
                .blocked_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("lost acknowledgement"))
        );
        let record = store.record(request.attempt_id, &call)?;
        assert!(matches!(record.state, AttemptState::Starting { .. }));
        let recorded_route = record.resolved_route.as_ref().ok_or("resolved route")?;
        assert_eq!(recorded_route.provider, route().provider);
        assert_eq!(recorded_route.model, route().model);
        assert_eq!(recorded_route.effort, route().effort);
        assert!(custody::reservation_present(
            &store.attempt_dir(record.attempt_id, false)?,
            RunStore::scope(&record)
        )?);
        assert!(start()?.is_empty());
        assert_eq!(acquisitions.get(), 1);
        assert_eq!(store.record(record.attempt_id, &call)?, record);
        Ok(())
    }

    // Spec: docs/specs/retry-owner.md#admission-is-distinct-from-observation
    #[test]
    fn local_handoff_failure_retains_preparation_fallback_evidence()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        for safety in [
            None,
            Some(crate::HelperSafety::Unavailable),
            Some(crate::HelperSafety::OpaqueShellCommand),
        ] {
            for cancelled in [false, true] {
                let temp = tempfile::tempdir()?;
                let (clock, cancel) = (clock(), CancelToken::new());
                let call = call(&clock, &cancel);
                let context = context(temp.path())?;
                let store = RunStore::open(&context, &call)?;
                let request = input();
                store.create(&request, &call)?;
                let acquire = |directory, scope: Scope, binding| {
                    if cancelled {
                        let attempt = store
                            .attempt_dir(scope.attempt, false)
                            .expect("attempt directory");
                        let cancellation = crate::db::bytes(&serde_json::json!({
                        "schema_version": 1,
                        "scope": scope,
                        "requester": context.actor_id,
                        "request_id": "fixture-cancel",
                        "reason": provenant_supervisor::machine::StopReason::ExplicitCancellation
                    }))
                    .expect("cancel bytes");
                        artifacts::seal(&attempt, "cancel.json", &cancellation, RECORD_LIMIT)
                            .expect("seal cancellation");
                    }
                    custody::acquire_writer(
                        directory,
                        scope,
                        binding,
                        call.lock_budget(),
                        call.cancel,
                        call.clock,
                    )
                };
                let error = match safety {
                    None => RunError::GitUnavailable,
                    Some(safety) => RunError::DeliveryPrepare {
                        step: crate::DeliveryPrepareStep::CredentialHelper,
                        refusal: Some(crate::DeliveryPrepareRefusal::CredentialHelper(safety)),
                        reason: "fixture helper refusal".into(),
                    },
                };
                TEST_HANDOFF_FAILURE.with(|fault| *fault.borrow_mut() = Some(error));
                let result = store.start_inner(
                    request.attempt_id,
                    &crate::dispatch_tests::Ready,
                    &|_, _| Ok(Vec::new()),
                    &acquire,
                    None,
                    &call,
                )?;
                assert!(matches!(result.as_slice(), [Started::Refused { .. }]));
                let record = store.record(request.attempt_id, &call)?;
                assert_eq!(record.provider_launched, Some(false));
                assert_eq!(
                    record.preparation_failure,
                    (!cancelled && safety != Some(crate::HelperSafety::OpaqueShellCommand))
                        .then_some(provenant_records::run::PreparationFailure::AdapterUnavailable)
                );
                assert!(
                    matches!(record.state, AttemptState::Terminal { outcome, .. }
            if outcome == if cancelled { Outcome::Cancelled } else { Outcome::Rejected })
                );
                assert!(store.custody_released(&record, &call)?);
                let reopened = RunStore::open(&context, &call)?;
                assert_eq!(
                    reopened
                        .record(request.attempt_id, &call)?
                        .preparation_failure,
                    record.preparation_failure
                );
            }
        }
        Ok(())
    }

    #[test]
    fn local_handoff_write_failure_returns_error_without_reporting_withdrawal()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let before = std::cell::RefCell::new(None);
        let acquire = |directory, scope: Scope, binding| {
            let lease = custody::acquire_writer(
                directory,
                scope,
                binding,
                call.lock_budget(),
                call.cancel,
                call.clock,
            )?;
            *before.borrow_mut() =
                Some(store.record(scope.attempt, &call).expect("starting record"));
            store.db.execute_batch("CREATE TEMP TRIGGER fail_handoff_withdraw BEFORE UPDATE ON attempts BEGIN SELECT RAISE(ABORT, 'injected withdrawal write'); END;").expect("inject write failure");
            Ok(lease)
        };
        TEST_HANDOFF_FAILURE.with(|fault| *fault.borrow_mut() = Some(RunError::GitUnavailable));
        let result = store.start_inner(
            request.attempt_id,
            &crate::dispatch_tests::Ready,
            &|_, _| Ok(Vec::new()),
            &acquire,
            None,
            &call,
        );
        assert!(matches!(result, Err(RunError::Sqlite(_))));
        let before = before.into_inner().ok_or("starting record")?;
        assert!(matches!(before.state, AttemptState::Starting { .. }));
        assert_eq!(store.record(before.attempt_id, &call)?, before);
        let reopened = RunStore::open(&context(temp.path())?, &call)?;
        assert_eq!(reopened.record(before.attempt_id, &call)?, before);
        assert_eq!(
            reopened
                .operation(&request.operation_id, &call)?
                .ok_or("operation")?
                .state,
            OperationState::Accepted
        );
        Ok(())
    }

    #[test]
    fn failed_local_handoff_withdrawal_keeps_starting_record_and_reservation()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let id = request.attempt_id;
        let record = store.mark_starting(
            &store.record(id, &call)?,
            &route(),
            &[],
            &Default::default(),
            None,
            &call,
        )?;
        let directory = store.attempt_dir(id, false)?;
        let scope = RunStore::scope(&record);
        let lease = custody::acquire_writer(
            directory.try_clone()?,
            scope,
            custody::WriterBinding::read_only(),
            call.lock_budget(),
            call.cancel,
            call.clock,
        )?;
        let before = store.record(id, &call)?;
        store.db.execute_batch("CREATE TEMP TRIGGER fail_withdraw BEFORE UPDATE ON attempts BEGIN SELECT RAISE(ABORT, 'fixture withdrawal write'); END;")?;
        let result = store.withdraw(
            id,
            before.state.clone(),
            Outcome::Rejected,
            "local handoff failed",
            call.clock.wall_now()?,
            &call,
        );
        assert!(matches!(result, Err(RunError::Sqlite(_))));
        assert_eq!(store.record(id, &call)?, before);
        assert!(custody::reservation_present(&directory, scope)?);
        drop(lease);
        Ok(())
    }

    #[test]
    fn failed_unknown_disposition_write_keeps_custody_and_prior_operation()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (clock, cancel) = (clock(), CancelToken::new());
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context(temp.path())?, &call)?;
        let request = input();
        store.create(&request, &call)?;
        let id = request.attempt_id;
        store.mark_starting(
            &store.record(id, &call)?,
            &route(),
            &[],
            &Default::default(),
            None,
            &call,
        )?;
        let record = store.claim(id, &clock, &call)?.ok_or("claim")?;
        let scope = RunStore::scope(&record);
        let directory = store.attempt_dir(record.attempt_id, false)?;
        let lease = custody::acquire_writer(
            directory.try_clone()?,
            scope,
            custody::WriterBinding::read_only(),
            call.lock_budget(),
            call.cancel,
            call.clock,
        )?;
        let prior = store
            .operation(&request.operation_id, &call)?
            .ok_or("operation")?;
        store.db.execute_batch("CREATE TEMP TRIGGER fail_unknown BEFORE UPDATE OF operation_record ON attempts BEGIN SELECT RAISE(ABORT, 'fixture unknown write'); END;")?;
        assert!(matches!(
            store.launch_unknown(request.attempt_id, "fixture lost acknowledgement", &call),
            Err(RunError::Sqlite(_))
        ));
        assert_eq!(store.operation(&request.operation_id, &call)?, Some(prior));
        assert!(custody::reservation_present(&directory, scope)?);
        store.db.execute_batch("DROP TRIGGER fail_unknown")?;
        store.launch_unknown(request.attempt_id, "fixture lost acknowledgement", &call)?;
        assert_eq!(
            store
                .operation(&request.operation_id, &call)?
                .ok_or("operation")?
                .state,
            OperationState::LaunchUnknown
        );
        assert!(custody::reservation_present(&directory, scope)?);
        drop(lease);
        Ok(())
    }

    #[test]
    fn failed_withdrawal_blocks_the_operation_without_relaunch()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        for fail_save in [false, true] {
            let temp = tempfile::tempdir()?;
            let (clock, cancel) = (clock(), CancelToken::new());
            let call = call(&clock, &cancel);
            let store = RunStore::open(&context(temp.path())?, &call)?;
            let request = input();
            store.create(&request, &call)?;
            let acquisitions = std::cell::Cell::new(0);
            let acquire = |directory: provenant_os::fs::Directory, scope: Scope, binding| {
                acquisitions.set(acquisitions.get() + 1);
                let slot = directory.try_clone()?;
                let lease = custody::acquire_writer(
                    directory,
                    scope,
                    binding,
                    call.lock_budget(),
                    call.cancel,
                    call.clock,
                )?;
                slot.open_directory(std::ffi::OsStr::new(&scope.attempt.to_string()))?
                    .mkdir(std::ffi::OsStr::new("settlement.json"), 0o700)?;
                let mut changed = store.record(scope.attempt, &call).expect("attempt record");
                changed.revision += 1;
                store
                    .write(&call, |tx| {
                        tx.execute(
                            "UPDATE attempts SET revision=?1, record=?2 WHERE id=?3",
                            params![
                                i64::try_from(changed.revision).expect("fixture revision"),
                                crate::db::bytes(&changed)?,
                                scope.attempt.to_string()
                            ],
                        )?;
                        Ok(())
                    })
                    .expect("change attempt before handoff");
                if fail_save {
                    store.db.execute_batch("CREATE TEMP TRIGGER fail_blocked BEFORE UPDATE OF operation_record ON attempts BEGIN SELECT RAISE(ABORT, 'fixture blocked write'); END;").expect("inject write failure");
                }
                Ok(lease)
            };
            let launch = || {
                store.start_inner(
                    request.attempt_id,
                    &crate::dispatch_tests::Ready,
                    &|_, _| Ok(Vec::new()),
                    &acquire,
                    None,
                    &call,
                )
            };
            if fail_save {
                assert!(matches!(launch(), Err(RunError::Sqlite(_))));
                store.db.execute_batch("DROP TRIGGER fail_blocked")?;
            } else {
                assert!(
                    matches!(launch()?.as_slice(), [Started::Blocked { error, .. }] if error.contains("changed before handoff") && error.contains("custody withdrawal"))
                );
            }
            let operation = store
                .operation(&request.operation_id, &call)?
                .ok_or("operation")?;
            if fail_save {
                assert_eq!(operation.state, OperationState::Accepted);
                assert!(operation.blocked_reason.is_none());
            } else {
                assert_eq!(operation.state, OperationState::Blocked);
                assert!(
                    operation
                        .blocked_reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains("custody withdrawal"))
                );
            }
            let reopened = RunStore::open(&context(temp.path())?, &call)?;
            assert_eq!(
                reopened.operation(&request.operation_id, &call)?,
                Some(operation)
            );
            let record = store.record(request.attempt_id, &call)?;
            assert!(custody::reservation_present(
                &store.attempt_dir(record.attempt_id, false)?,
                RunStore::scope(&record)
            )?);
            assert!(launch()?.is_empty());
            assert_eq!(acquisitions.get(), 1);
        }
        Ok(())
    }
}
