use super::*;
use provenant_fabric_runtime::runs::SubmissionReceipt;

/// Restore the requester's lane environment when a supervisor advances a graph.
pub(super) fn restore_graph_lane_path(
    factory: &Factory,
    graph_id: &str,
    host_launch: &mut provenant_run::HostLaunchContext,
) -> Result<(), FacadeError> {
    let execution = provenant_fabric_runtime::graph::FileJournal::execution(
        &factory.context.roots.state,
        factory.context.identity.project,
        graph_id,
    )
    .map_err(graph_journal_error)?;
    if let Some(path) = execution.and_then(|execution| execution.requester_path) {
        host_launch.lane_path = Some(path);
    }
    Ok(())
}

struct SubmissionPolicy<'a> {
    facts: &'a provenant_confinement::worktrees::RepoFacts,
    access: provenant_records::run::LaneAccessRequest,
    settlement_retry_limit: Option<u8>,
    attempt: Option<provenant_fabric_runtime::graph::AttemptSpec>,
    refusal: provenant_run::RefusalContext,
}

pub(crate) struct BinaryRunOwner<'a> {
    pub(crate) factory: &'a Factory,
    /// False only at peer ingress: no forwarding, and writers name a new
    /// worktree instead of a path.
    pub(crate) allow_remote: bool,
    /// Replay submissions under this actor instead of the process's own.
    pub(crate) actor: Option<provenant_core::ActorId>,
    /// Only the direct chair entry point supplies a verified origin.
    pub(crate) chair: Option<provenant_records::custody::Chair>,
}

fn output_lane_row(
    record: &provenant_run::AttemptRecord,
    root: &Path,
    now: Option<provenant_core::WallTime>,
    peer_output: bool,
) -> provenant_records::wire::LaneRow {
    let _ = peer_output;
    provenant_cli::run::project_lane_presence_only(record, root, now)
}

#[cfg(test)]
mod output_projection_tests {
    #[test]
    // Spec: docs/specs/state.md#config-never-widens-authority
    fn peer_output_preserves_binding_refusal_paths() {
        use super::*;
        use provenant_core::{AttemptId, Digest, ProjectId, WallTime};
        use provenant_records::{CanonicalV1, run::CauseKind};

        fn attempt(state: serde_json::Value) -> provenant_run::AttemptRecord {
            serde_json::from_value(serde_json::json!({
                "schema_version": 1,
                "attempt_id": AttemptId::from_bytes([1; 16]),
                "project_id": ProjectId::from_bytes([3; 16]),
                "key": provenant_records::WorkKey::new(
                    ProjectId::from_bytes([3; 16]),
                    "graph",
                    "node",
                    1
                ).unwrap(),
                "attempt_number": 1,
                "revision": 1,
                "generation": 0,
                "requested_route": {"kind":"model","provider":"fixture","model":"fixture/model"},
                "authority_digest": Digest::from_bytes([5; 32]),
                "queued_at": WallTime::from_micros(1).unwrap(),
                "state": state,
                "usage": {},
                "read_only_writable": [],
                "protected_paths": [],
                "trace": {},
                "prompt": {
                    "path":{"encoding":"utf8","path":"prompt.txt"},
                    "digest":CanonicalV1::file_digest(b""),
                    "bytes":0,
                    "complete":true,
                    "redacted":false
                }
            }))
            .unwrap()
        }

        let private_path = "/private/host-state/projects/fixture";
        let private_repair = "chmod 700 /private/host-state/projects/fixture";
        let unsafe_binding = attempt(serde_json::json!({
            "state":"terminal",
            "outcome":"permission_denied",
            "exit_code":null,
            "finished_at":WallTime::from_micros(2).unwrap(),
            "cause":"project_binding_directory_unsafe",
            "terminal_note":private_repair,
            "reason":format!("{private_path} has unsafe ownership or permissions")
        }));
        let local = output_lane_row(&unsafe_binding, Path::new("/"), None, false);
        let peer = output_lane_row(&unsafe_binding, Path::new("/"), None, true);
        assert!(local.reason.as_deref().is_some_and(|reason| {
            reason.contains(private_path) && reason.contains(private_repair)
        }));
        let remote_reason = peer.reason.expect("peer diagnostic");
        assert!(remote_reason.starts_with(CauseKind::ProjectBindingDirectoryUnsafe.detail()));
        assert!(remote_reason.contains(private_path));
        assert!(remote_reason.contains(private_repair));

        // Text that merely looks like a private path is not classified by its
        // contents and remains untouched when the sealed cause is unrelated.
        let user_text = format!("user prompt contains {private_path}");
        let unrelated = attempt(serde_json::json!({
            "state":"terminal",
            "outcome":"permission_denied",
            "exit_code":null,
            "finished_at":WallTime::from_micros(3).unwrap(),
            "cause":"access_policy_refused",
            "terminal_note":user_text.clone(),
            "reason":user_text
        }));
        let remote_unrelated = output_lane_row(&unrelated, Path::new("/"), None, true);
        assert!(
            remote_unrelated
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains(&user_text))
        );
    }

    #[test]
    // Spec: docs/specs/state.md#config-never-widens-authority
    fn peer_event_output_preserves_binding_diagnostics() {
        use provenant_core::{AttemptId, ProjectId, WallTime};
        use provenant_records::run::{AttemptState, CauseKind, Outcome, RunEvent};

        fn event(sequence: u64, cause: CauseKind, reason: String, note: String) -> RunEvent {
            RunEvent {
                extra: Default::default(),
                schema_version: 1,
                sequence,
                project_id: ProjectId::from_bytes([3; 16]),
                attempt_id: AttemptId::from_bytes([1; 16]),
                revision: sequence,
                change: AttemptState::Terminal {
                    extra: Default::default(),
                    cause: Some(cause),
                    terminal_note: Some(note),
                    stop: None,
                    outcome: Outcome::PermissionDenied,
                    exit_code: None,
                    finished_at: WallTime::from_micros(i64::try_from(sequence).unwrap()).unwrap(),
                    reason: Some(reason),
                },
                trace: Default::default(),
            }
        }

        let private_path = "/private/host-state/projects/fixture";
        let private_repair = "chmod 700 /private/host-state/projects/fixture";
        let user_prompt = "retain prompt text mentioning /private/prompt-data".to_owned();
        let original = vec![
            event(
                1,
                CauseKind::ProjectBindingDirectoryUnsafe,
                format!("{private_path} has unsafe ownership or permissions"),
                private_repair.into(),
            ),
            event(
                2,
                CauseKind::AccessPolicyRefused,
                user_prompt.clone(),
                user_prompt.clone(),
            ),
        ];
        let remote = original;
        let bytes = serde_json::to_vec(&remote).unwrap();
        let projected = String::from_utf8(bytes.clone()).unwrap();
        assert!(projected.contains(private_path));
        assert!(projected.contains(private_repair));
        assert!(projected.contains(&user_prompt));
        assert!(matches!(
            &remote[0].change,
            AttemptState::Terminal {
                cause: Some(CauseKind::ProjectBindingDirectoryUnsafe),
                ..
            }
        ));
        assert!(matches!(
            &remote[1].change,
            AttemptState::Terminal {
                reason: Some(reason),
                terminal_note: Some(note),
                cause: Some(CauseKind::AccessPolicyRefused),
                ..
            } if reason == &user_prompt && note == &user_prompt
        ));
    }

    #[test]
    // Spec: docs/specs/supervisor.md#read-only-writer-presence
    fn peer_output_reports_unknown_without_proof_and_settling_on_a_sealed_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::*;
        use provenant_core::{AttemptId, Digest, ProjectId, WallTime};
        use provenant_records::CanonicalV1;
        use std::os::unix::fs::PermissionsExt;

        fn attempt(state: serde_json::Value) -> provenant_run::AttemptRecord {
            serde_json::from_value(serde_json::json!({
                "schema_version": 1,
                "attempt_id": AttemptId::from_bytes([1; 16]),
                "project_id": ProjectId::from_bytes([3; 16]),
                "key": provenant_records::WorkKey::new(
                    ProjectId::from_bytes([3; 16]),
                    "graph",
                    "node",
                    1
                ).unwrap(),
                "attempt_number": 1,
                "revision": 1,
                "generation": 0,
                "requested_route": {"kind":"model","provider":"fixture","model":"fixture/model"},
                "authority_digest": Digest::from_bytes([5; 32]),
                "queued_at": WallTime::from_micros(1).unwrap(),
                "state": state,
                "usage": {},
                "read_only_writable": [],
                "protected_paths": [],
                "trace": {},
                "prompt": {
                    "path":{"encoding":"utf8","path":"prompt.txt"},
                    "digest":CanonicalV1::file_digest(b""),
                    "bytes":0,
                    "complete":true,
                    "redacted":false
                }
            }))
            .unwrap()
        }

        let record = attempt(serde_json::json!({"state":"running"}));
        let temp = tempfile::tempdir()?;
        let missing = output_lane_row(&record, temp.path(), None, true);
        assert_eq!(missing.state, "unknown");
        assert_eq!(
            missing.presence,
            Some(provenant_records::wire::LanePresence::Unknown)
        );

        let attempts = temp.path().join("attempts");
        let attempt_dir = attempts.join(record.attempt_id.to_string());
        std::fs::create_dir(&attempts)?;
        std::fs::set_permissions(&attempts, std::fs::Permissions::from_mode(0o700))?;
        std::fs::create_dir(&attempt_dir)?;
        std::fs::set_permissions(&attempt_dir, std::fs::Permissions::from_mode(0o700))?;
        let exit = attempt_dir.join("process-exit.json");
        std::fs::write(&exit, b"sealed exit evidence")?;
        std::fs::set_permissions(&exit, std::fs::Permissions::from_mode(0o600))?;
        let settling = output_lane_row(&record, temp.path(), None, true);
        assert_eq!(settling.state, "settling");
        assert_eq!(
            settling.presence,
            Some(provenant_records::wire::LanePresence::Settling)
        );
        Ok(())
    }

    #[test]
    // Spec: docs/specs/supervisor.md#read-only-writer-presence
    fn serialised_peer_output_keeps_presence_and_host_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::*;
        use provenant_core::{AttemptId, Digest, ProjectId, WallTime};
        use provenant_records::CanonicalV1;
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let root = provenant_os::fs::canonicalize(temp.path())?;
        let artifact = serde_json::json!({
            "path":{"encoding":"utf8","path":"result.md"},
            "digest":CanonicalV1::file_digest(b""),
            "bytes":0,
            "complete":true,
            "redacted":false
        });
        let record: provenant_run::AttemptRecord = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "attempt_id": AttemptId::from_bytes([1; 16]),
            "project_id": ProjectId::from_bytes([3; 16]),
            "key": provenant_records::WorkKey::new(
                ProjectId::from_bytes([3; 16]),
                "graph",
                "node",
                1
            )?,
            "attempt_number": 1,
            "revision": 1,
            "generation": 0,
            "requested_route": {"kind":"model","provider":"fixture","model":"fixture/model"},
            "authority_digest": Digest::from_bytes([5; 32]),
            "queued_at": WallTime::from_micros(1)?,
            "state": {"state":"running"},
            "usage": {},
            "read_only_writable": [],
            "protected_paths": [],
            "trace": {},
            "prompt": artifact.clone(),
            "result": artifact,
        }))?;
        let attempt_dir = root.join("attempts").join(record.attempt_id.to_string());
        std::fs::create_dir_all(&attempt_dir)?;
        for directory in [root.join("attempts"), attempt_dir.clone()] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
        }
        let exit = attempt_dir.join("process-exit.json");
        std::fs::write(&exit, b"sealed exit evidence")?;
        std::fs::set_permissions(&exit, std::fs::Permissions::from_mode(0o600))?;
        // Structured path wire stores the absolute path without its leading slash.
        let host_root = root.to_str().ok_or("utf8 root")?.trim_start_matches('/');

        // A caller on this host sees the artefact path, so the record does
        // carry host-local paths for the peer projection to withhold.
        let local = serde_json::to_string(&provenant_cli::run::project_lane_with_census(
            &record,
            &[],
            &root,
            None,
            true,
            Err(()),
        ))?;
        assert!(local.contains(host_root), "{local}");

        for peer_output in [true, false] {
            let row = output_lane_row(&record, &root, None, peer_output);
            assert_eq!(row.state, "settling");
            assert_eq!(
                row.presence,
                Some(provenant_records::wire::LanePresence::Settling)
            );
            let wire = serde_json::to_string(&row)?;
            assert!(wire.contains(host_root), "{wire}");
        }
        Ok(())
    }
}

/// Retain admitted preparation records when the CLI projects a launch refusal.
/// Callers still classify the durable records with `BinaryRunOwner::receipt`.
pub(crate) fn recover_accepted_launch(
    session: &provenant_cli::run::Session,
    operation_id: &provenant_core::OperationId,
    call: &provenant_run::Request<'_>,
    submitted: Result<
        (provenant_run::AttemptRecord, Vec<provenant_run::Started>),
        provenant_cli::run::Fail,
    >,
) -> Result<(provenant_run::AttemptRecord, Vec<provenant_run::Started>), provenant_cli::run::Fail> {
    match submitted {
        // The CLI reports an all-refused launch batch as an error even
        // after admitting its terminal preparation records. The graph
        // must observe those records, including typed fallback evidence;
        // receipt() still rejects sealed policy refusals and custody.
        Err(fail) if fail.kind == provenant_run::ErrorKind::Refused => {
            match session.store.operation(operation_id, call)? {
                Some(operation)
                    if matches!(
                        operation.state,
                        provenant_run::OperationState::Accepted
                            | provenant_run::OperationState::Terminal
                    ) =>
                {
                    let admitted = session.store.operation_attempt(operation_id, call)?;
                    Ok((session.store.record(admitted, call)?, Vec::new()))
                }
                _ => Err(fail),
            }
        }
        result => result,
    }
}

pub(crate) fn peer_result<T>(
    result: Result<T, FacadeError>,
    wrap: impl FnOnce(T) -> PeerResult,
) -> PeerResult {
    match result {
        Ok(value) => wrap(value),
        Err(error) => PeerResult::Error {
            data: provenant_fabric_runtime::hosts::PeerResultError {
                extra: Default::default(),
                error,
            },
            extra: Default::default(),
        },
    }
}
/// How many leading events fit in a JSON array of at most `max_bytes`.
pub(crate) fn events_within<T: serde::Serialize>(
    events: &[T],
    max_bytes: u64,
) -> Result<usize, FacadeError> {
    let mut size = 2;
    for (index, event) in events.iter().enumerate() {
        let len = serde_json::to_vec(event)
            .map_err(|_| FacadeError::StateCorrupt)?
            .len() as u64;
        size += len + u64::from(index > 0);
        if size > max_bytes {
            return Ok(index);
        }
    }
    Ok(events.len())
}
pub(crate) fn run_error(error: provenant_run::RunError) -> FacadeError {
    // Preserve resource contention through the public error boundary; an
    // immediate repository probe must schedule a retry, not fail the writer.
    if matches!(
        &error,
        provenant_run::RunError::Writer(
            provenant_confinement::worktrees::WorktreeError::ManagedPathMismatch { .. }
        )
    ) {
        let diagnostic = error.diagnostic(provenant_records::diagnostic::Destination::Local);
        return FacadeError::DispatchRefused {
            fact: None,
            disk: None,
            reason: format!(
                "{}; use `--branch` to create a writer in the configured layout, or select an existing checkout with `--worktree`",
                diagnostic.detail.unwrap_or_else(|| {
                    "requested writer path does not match the configured project worktree layout"
                        .into()
                })
            ),
        };
    }
    if matches!(
        &error,
        provenant_run::RunError::Filesystem(provenant_os::fs::FsError::LockTimeout { .. })
    ) {
        return FacadeError::Busy;
    }
    if let provenant_run::RunError::Writer(writer) = &error {
        match writer {
            provenant_confinement::worktrees::WorktreeError::LockBusy => {
                return FacadeError::WriterLockBusy { holder: None };
            }
            provenant_confinement::worktrees::WorktreeError::RegistryLockTimeout { holder } => {
                return FacadeError::WriterLockBusy { holder: *holder };
            }
            _ => {}
        }
    }
    if let provenant_run::RunError::Writer(writer) = &error
        && let Some((operation, lock_failure)) = writer.mutation_failure()
    {
        return FacadeError::GitMutationFailed {
            operation,
            lock_failure,
        };
    }

    if matches!(
        &error,
        provenant_run::RunError::Writer(
            provenant_confinement::worktrees::WorktreeError::CheckedOut
        )
    ) {
        return FacadeError::DispatchRefused {
            fact: Some(provenant_fabric_runtime::coordination::facade::DispatchRefusalFact::CheckedOutWriter),
            disk: None,
            reason: String::new(),
        };
    }
    if let provenant_run::RunError::Writer(
        provenant_confinement::worktrees::WorktreeError::Dirty(paths),
    ) = &error
    {
        return FacadeError::DispatchRefused {
            fact: Some(
                provenant_fabric_runtime::coordination::facade::DispatchRefusalFact::DirtyWriter {
                    paths: provenant_records::diagnostic::safe_text(paths),
                },
            ),
            disk: None,
            reason: String::new(),
        };
    }
    // The unresolvable ref is the caller's own input; name it instead of
    // collapsing to a bare "invalid input".
    if let provenant_run::RunError::InvalidBase(base) = &error {
        return FacadeError::invalid(
            provenant_fabric_runtime::coordination::facade::InvalidInputDetail::UnresolvableBase(
                base.clone(),
            ),
        );
    }
    if let provenant_run::RunError::WorktreeMissing(path) = &error {
        return FacadeError::WorktreeMissing {
            path: Some(path.to_string_lossy().into_owned()),
            node: None,
        };
    }
    if let provenant_run::RunError::Input {
        kind: provenant_run::ErrorKind::Invalid,
        message,
    } = &error
    {
        return FacadeError::invalid(
            provenant_fabric_runtime::coordination::facade::InvalidInputDetail::InputReason(
                provenant_core::bounded_line(message, 4096),
            ),
        );
    }
    if let provenant_run::RunError::Writer(
        provenant_confinement::worktrees::WorktreeError::WriterBusy { holder },
    ) = &error
    {
        return FacadeError::WriterBusy { holder: *holder };
    }
    if let provenant_run::RunError::Writer(
        provenant_confinement::worktrees::WorktreeError::WriterLeaseHeld {
            holder,
            branch,
            worktree,
            age,
            live,
        },
    ) = &error
    {
        return FacadeError::WriterLeaseHeld {
            holder: Some(*holder),
            branch: Some(branch.clone()),
            worktree: Some(worktree.to_string_lossy().into_owned()),
            age: Some(age.clone()),
            live: *live,
        };
    }
    fail_error(error.into())
}
pub(crate) fn fail_error(fail: provenant_cli::run::Fail) -> FacadeError {
    use provenant_records::diagnostic::DiagnosticFact;
    let fact = fail
        .projection
        .as_ref()
        .and_then(|value| value.fact.as_ref());
    if fail.detail.is_none() {
        match fact {
            Some(DiagnosticFact::CredentialGrant { access }) => {
                return FacadeError::CredentialRoot {
                    access: (*access).into(),
                };
            }
            Some(DiagnosticFact::DeliveryLimit(fact)) => {
                return FacadeError::HostDeliveryLimit { fact: fact.clone() };
            }
            Some(DiagnosticFact::DeliveryStage(stage)) => {
                return FacadeError::HostDeliveryStage { stage: *stage };
            }
            Some(DiagnosticFact::GenerationConflict(current_generation)) => {
                return FacadeError::GenerationConflict {
                    current_generation: *current_generation,
                };
            }
            Some(DiagnosticFact::WorktreeUnregistered) => {
                return FacadeError::WorktreeUnregistered {
                    path: "inspect worktree registration".into(),
                };
            }
            Some(DiagnosticFact::Filesystem {
                operation,
                detail,
                cause,
            }) => {
                let source = detail
                    .as_ref()
                    .and_then(|detail| detail.source.as_deref())
                    .or(*cause);
                let path = detail
                    .as_ref()
                    .and_then(|detail| detail.path.as_deref())
                    .map(std::path::Path::new);
                return FacadeError::io_failure(
                    *operation,
                    path,
                    source
                        .as_ref()
                        .map(|source| source as &dyn std::fmt::Display),
                );
            }
            Some(DiagnosticFact::DiskPressure {
                available,
                floor,
                reclaimed,
                origin,
            }) => {
                return FacadeError::DispatchRefused {
                    fact: None,
                    reason: "insufficient disk space".into(),
                    disk: Some(
                        provenant_fabric_runtime::coordination::facade::DiskPressure {
                            available: *available,
                            floor: *floor,
                            reclaimed: *reclaimed,
                            origin: *origin,
                        },
                    ),
                };
            }
            Some(DiagnosticFact::DiskUnobserved) => {
                return FacadeError::DispatchUnobserved {
                    reason: "disk observation failed".into(),
                };
            }
            Some(DiagnosticFact::PromptLimit { limit }) => {
                let field = "prompt".to_owned();
                return match usize::try_from(*limit) {
                    Ok(limit) => FacadeError::invalid(provenant_fabric_runtime::coordination::facade::InvalidInputDetail::FieldTooLarge { field, limit }),
                    Err(_) => FacadeError::field(field),
                };
            }
            Some(DiagnosticFact::Resource(fact)) => {
                if matches!(
                    fact,
                    provenant_records::diagnostic::ResourceFact::Processes { .. }
                ) {
                    return FacadeError::Io {
                        operation: "run operation".into(),
                        path: None,
                        delivery_limit: None,
                        delivery_stage: None,
                        resource: Some(Box::new(fact.clone())),
                        input_failure: None,
                        cause: None,
                    };
                }
                // Only a real confinement boundary keeps the umbrella code.
                // Resource facts attached to other kinds (disk floor, memory
                // pressure, lane cap, ...) fall through to their own code and
                // retain the projected fact detail.
                if fail.kind == provenant_run::ErrorKind::Confinement {
                    return FacadeError::ConfinementRefused {
                        resource: Some(fact.clone()),
                    };
                }
                if let FacadeError::RunKind { run_code, next, .. } =
                    facade_error_for_kind(fail.kind)
                {
                    return FacadeError::RunKind {
                        run_code,
                        next,
                        detail: None,
                        resource: Some(Box::new(fact.clone())),
                    };
                }
            }
            None => {}
        }
    }
    match fail.detail.map(|detail| *detail) {
        Some(FacadeError::WorktreeUnregistered { .. }) => FacadeError::WorktreeUnregistered {
            path: "inspect worktree registration".into(),
        },
        Some(FacadeError::Io {
            operation,
            path,
            delivery_limit,
            delivery_stage,
            resource,
            input_failure,
            cause,
        }) => FacadeError::Io {
            delivery_limit,
            delivery_stage,
            resource,
            input_failure,
            cause,
            operation,
            path,
        },
        Some(error @ FacadeError::InvalidInput { detail: None }) => {
            with_run_detail(error, fail.projection.as_deref())
        }
        Some(detail) => detail,
        None => {
            let error =
                with_run_detail(facade_error_for_kind(fail.kind), fail.projection.as_deref());
            match error {
                // A host-authored launch-input refusal always names its reason;
                // an unnamed `invalid input` is a defect.
                FacadeError::InvalidInput { detail: None } if !fail.message.is_empty() => {
                    FacadeError::invalid(
                        provenant_fabric_runtime::coordination::facade::InvalidInputDetail::InputReason(
                            provenant_core::bounded_line(&fail.message, 4096),
                        ),
                    )
                }
                other => other,
            }
        }
    }
}
/// Keep a refusal's local diagnostic text when only its kind survives to the
/// facade. Peer publication drops this field; the operator still sees why.
fn with_run_detail(
    error: FacadeError,
    projection: Option<&provenant_records::diagnostic::Diagnostic>,
) -> FacadeError {
    let Some(detail) = projection.and_then(|diagnostic| diagnostic.detail.clone()) else {
        return error;
    };
    match error {
        FacadeError::RunKind {
            run_code,
            next,
            resource,
            ..
        } => FacadeError::RunKind {
            run_code,
            next,
            detail: Some(detail),
            resource,
        },
        FacadeError::InvalidInput { detail: None } => FacadeError::invalid(
            provenant_fabric_runtime::coordination::facade::InvalidInputDetail::InputReason(detail),
        ),
        other => other,
    }
}
/// Translate a submission's refusal at the facade edge. Dispatch access
/// failures keep their own message; rendering it by kind would read as
/// invalid input instead of a refusal.
pub(crate) fn dispatch_refused(fail: provenant_cli::run::Fail) -> FacadeError {
    if let Some(provenant_records::diagnostic::DiagnosticFact::Resource(fact)) = fail
        .projection
        .as_ref()
        .and_then(|projection| projection.fact.as_ref())
    {
        let reason = match fact {
            provenant_records::diagnostic::ResourceFact::PacingReserve { .. } => {
                let detail = fail
                    .projection
                    .as_ref()
                    .and_then(|projection| projection.detail.as_deref())
                    .filter(|detail| !detail.is_empty());
                match detail {
                    Some(detail) if !fail.message.is_empty() => {
                        format!("{detail}; {}", fail.message)
                    }
                    Some(detail) => detail.to_owned(),
                    None => fail.message.clone(),
                }
            }
            _ => "dispatch was refused".into(),
        };
        return FacadeError::DispatchRefused {
            fact: Some(
                provenant_fabric_runtime::coordination::facade::DispatchRefusalFact::Resource(
                    fact.clone(),
                ),
            ),
            disk: None,
            reason: provenant_core::bounded_line(&reason, 4096),
        };
    }
    if matches!(
        fail.projection
            .as_ref()
            .and_then(|projection| projection.fact.as_ref()),
        Some(provenant_records::diagnostic::DiagnosticFact::DiskPressure { .. })
    ) {
        return fail_error(fail);
    }
    let reason = fail
        .projection
        .as_ref()
        .and_then(|projection| projection.detail.as_deref())
        .filter(|detail| !detail.is_empty())
        .unwrap_or(&fail.message);
    let reason = provenant_core::bounded_line(reason, 4096);
    match fail.detail.map(|detail| *detail) {
        Some(detail @ FacadeError::DispatchRefused { .. }) => detail,
        _ => FacadeError::DispatchRefused {
            fact: None,
            disk: None,
            reason,
        },
    }
}
/// The next step paired with a run kind that has no richer facade variant.
/// Codes come from `ErrorKind::code()`, already listed in `help --all`; this
/// table only supplies the repair action an operator can take.
fn run_kind_next(kind: provenant_run::ErrorKind) -> &'static str {
    use provenant_run::ErrorKind as E;
    match kind {
        E::Refused => "read the named refusal cause, change the request or policy, then retry",
        E::Unsupported => "use a route and adapter that support this launch",
        E::WriterScope => {
            "inspect the managed worktree layout and writer custody, then retry with --branch or an existing --worktree"
        }
        E::Confinement => "narrow the requested access to the confinement policy and retry",
        E::DiskFloor => {
            "run `provenant gc --apply` to free space above the configured floor, then retry"
        }
        E::MemoryPressure => {
            "wait for host memory pressure to ease or reduce concurrent lanes, then retry"
        }
        E::LaneCap => "wait for a lane slot or raise the configured lane cap, then retry",
        E::BuildSettings => "fix the named host lane build settings and retry",
        E::GuardianIdentity => "inspect guardian process identity and boot state, then retry",
        E::LaneContext
        | E::ParentAttempt
        | E::WorktreeRequired
        | E::SharedSettingsNeverSynced
        | E::UnknownAccount
        | E::DuplicatePacingProfile => {
            "supply the missing lane, parent or account context and retry"
        }
        E::ForgeQuota => "wait for the forge quota reset named in the refusal, then retry",
        E::Contention | E::Processes | E::MemoryFloor | E::StaleReadiness | E::HostClock => {
            "wait for the named host resource observation to settle, then retry"
        }
        E::Identity
        | E::Config
        | E::Limit
        | E::Prices
        | E::Fabric
        | E::Peer
        | E::PeerUnavailable
        | E::OwnerUnavailable
        | E::Internal
        | E::Git
        | E::Time
        | E::Entropy => "inspect the named host or peer failure and retry after repair",
        E::AmbiguousTarget
        | E::AbandonBlocked
        | E::WriterProjectMismatch
        | E::RetainedWriterImport
        | E::ObjectImportLimit
        | E::LaneTipUnrooted
        | E::UpgradeRequired => "resolve the named state or target condition before retrying",
        E::LaunchUnknown => {
            "reconcile the run and inspect its receipt before reusing the operation ID"
        }
        _ => "inspect the typed cause and repair it before retrying",
    }
}
fn run_kind_facade(kind: provenant_run::ErrorKind) -> FacadeError {
    FacadeError::RunKind {
        run_code: kind.code().into(),
        next: run_kind_next(kind).into(),
        detail: None,
        resource: None,
    }
}
/// Translate a typed run category at the command edge. `ErrorKind` is the one
/// categorisation of run errors; this only renders it. Kinds without a richer
/// facade variant keep their own stable code and repair action instead of
/// collapsing into one refusal.
pub(crate) fn facade_error_for_kind(kind: provenant_run::ErrorKind) -> FacadeError {
    use provenant_run::ErrorKind as E;
    match kind {
        E::WriterBusy => FacadeError::WriterBusy { holder: None },
        E::WriterLeaseHeld => FacadeError::WriterLeaseHeld {
            holder: None,
            branch: None,
            worktree: None,
            age: None,
            live: None,
        },
        E::WriterLockBusy => FacadeError::WriterLockBusy { holder: None },
        E::WriterUnknown => FacadeError::WriterUnknown,
        E::CredentialRoot => FacadeError::CredentialRoot {
            access: "requested".into(),
        },
        E::LaneDepth => FacadeError::LaneDepth,
        E::Invalid => FacadeError::InvalidInput { detail: None },
        E::WorktreeNotApplicable => FacadeError::WorktreeNotApplicable,
        E::UnknownHost => FacadeError::UnknownHost,
        E::WorktreeMissing => FacadeError::WorktreeMissing {
            path: None,
            node: None,
        },
        E::NotFound => FacadeError::NotFound,
        E::Conflict => FacadeError::Conflict,
        E::OperationConflict => FacadeError::OperationConflict,
        E::Nonterminal => FacadeError::NotTerminal,
        E::Cancelled => FacadeError::Cancelled,
        E::Timeout => FacadeError::Timeout,
        E::QueueFull => FacadeError::Busy,
        E::Io => FacadeError::io("run operation"),
        E::ContinuationUnsupported => FacadeError::ContinuationUnsupported,
        E::ProviderStateExpired => FacadeError::ProviderStateExpired,
        E::OwnerUnavailable => FacadeError::OwnerUnavailable,
        E::StateCorrupt => FacadeError::StateCorrupt,
        E::BaseUnreachable => FacadeError::BaseUnreachable,
        E::BranchExists => FacadeError::BranchExists,
        E::LaneCoordinationRefused => FacadeError::LaneCoordinationRefused,
        E::UpgradeRefused => FacadeError::UpgradeRefused,
        E::PeerVersion => FacadeError::PeerVersion,
        other => run_kind_facade(other),
    }
}
fn cause(lane: &provenant_run::AttemptRecord) -> Option<provenant_records::run::CauseKind> {
    lane.state.cause()
}
/// Only positive sealed evidence of a pre-launch refusal can reject a replay.
pub(crate) fn durable_launch_refusal(
    lanes: &[provenant_run::AttemptRecord],
) -> Option<provenant_core::AttemptId> {
    use provenant_records::run::{AttemptState, CauseKind, SettlementClass};
    (!lanes.is_empty()
        && lanes.iter().all(|lane| {
            lane.provider_launched == Some(false)
                && lane.settlement_class == Some(SettlementClass::PreLaunchRefusal)
                && matches!(lane.state, AttemptState::Terminal { .. })
                && (cause(lane).is_some_and(|cause| {
                    matches!(
                        cause,
                        CauseKind::DiskFloor
                            | CauseKind::DiskObservationUnavailable
                            | CauseKind::RetainedWriterImport
                    )
                }) || lane.skipped_routes.iter().any(|route| {
                    route.cause == Some(provenant_records::RouteExclusionReason::PacingReserve)
                }))
        }))
    .then(|| lanes[0].attempt_id)
}

/// Whether a launch batch is refused, judged identically on first call and
/// replay. Preparation failures are accepted terminal attempts: graph routing
/// observes their typed outcome and may advance to a fallback route. Only
/// retained custody, or sealed pre-launch evidence whose typed cause names the
/// refusal, refuses. Pacing reasons carry the router-owned skipped-route summary;
/// other reasons use typed text, never a refusal's source text.
pub(crate) fn launch_refusal(
    started: &[provenant_run::Started],
    lanes: &[provenant_run::AttemptRecord],
) -> Option<FacadeError> {
    let blocked = started
        .iter()
        .filter_map(|item| match item {
            provenant_run::Started::Blocked { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !blocked.is_empty()
        && started.iter().all(|item| {
            matches!(
                item,
                provenant_run::Started::Blocked { .. } | provenant_run::Started::Refused { .. }
            )
        })
    {
        return Some(FacadeError::DispatchRefused {
            fact: None,
            disk: None,
            reason: blocked
                .iter()
                .map(|attempt| format!("{attempt}: launch blocked by retained custody"))
                .collect::<Vec<_>>()
                .join("; "),
        });
    }
    let sealed: Vec<provenant_run::AttemptRecord> = if started.is_empty() {
        lanes.to_vec()
    } else if started.iter().all(|item| {
        matches!(
            item,
            provenant_run::Started::Refused {
                kind: provenant_run::RefusalKind::Policy
                    | provenant_run::RefusalKind::PolicyResource(_)
                    | provenant_run::RefusalKind::PacingReserve
                    | provenant_run::RefusalKind::PacingReserveResource(_)
                    | provenant_run::RefusalKind::RetainedImport { .. },
                ..
            }
        )
    }) {
        lanes
            .iter()
            .filter(|lane| {
                started.iter().any(|item| {
                    matches!(item, provenant_run::Started::Refused { attempt, .. } if *attempt == lane.attempt_id)
                })
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    durable_launch_refusal(&sealed)?;
    let pacing = sealed
        .iter()
        .flat_map(|lane| &lane.skipped_routes)
        .find_map(|route| {
            if route.cause != Some(provenant_records::RouteExclusionReason::PacingReserve) {
                return None;
            }
            match route.diagnostic().fact {
                Some(provenant_records::diagnostic::DiagnosticFact::Resource(
                    fact @ provenant_records::diagnostic::ResourceFact::PacingReserve { .. },
                )) => Some(fact),
                _ => None,
            }
        });
    Some(FacadeError::DispatchRefused {
        fact: pacing
            .map(provenant_fabric_runtime::coordination::facade::DispatchRefusalFact::Resource),
        disk: None,
        reason: sealed
            .iter()
            .map(|lane| {
                let pacing = lane
                    .skipped_routes
                    .iter()
                    .filter(|route| {
                        route.cause == Some(provenant_records::RouteExclusionReason::PacingReserve)
                    })
                    .map(provenant_records::run::SkippedRoute::describe)
                    .collect::<Vec<_>>()
                    .join("; ");
                let reason = if pacing.is_empty() {
                    cause(lane)
                        .map(|cause| cause.detail())
                        .unwrap_or("pacing reserve refused")
                } else {
                    &pacing
                };
                format!("{}: {reason}", lane.attempt_id)
            })
            .collect::<Vec<_>>()
            .join("; "),
    })
}

impl BinaryRunOwner<'_> {
    pub(crate) fn call<'a>(&'a self, cancel: &'a CancelToken) -> provenant_run::Request<'a> {
        provenant_run::Request {
            clock: &self.factory.clock,
            cancel,
        }
    }
    pub(crate) fn session(
        &self,
        cancel: &CancelToken,
    ) -> Result<provenant_cli::run::Session, FacadeError> {
        let ctx = &self.factory.context;
        let context = provenant_run::ExecutionContext {
            state_root: ctx.roots.state.clone(),
            project_id: ctx.identity.project,
            actor_id: self.actor.unwrap_or(ctx.identity.inbox.actor),
            read_prompts: true,
        };
        let store = provenant_run::RunStore::open(&context, &self.call(cancel))
            .map_err(run_error)?
            .with_host(ctx.identity.host);
        let chair = (context.actor_id == ctx.identity.inbox.actor)
            .then(|| provenant_cli::fabric::current_chair(ctx).map_err(|error| error.to_string()));
        Ok(provenant_cli::run::Session {
            store,
            context,
            chair,
        })
    }
    pub(crate) fn session_with_facts(
        &self,
        cancel: &CancelToken,
        facts: &provenant_confinement::worktrees::RepoFacts,
    ) -> Result<provenant_cli::run::Session, FacadeError> {
        let mut session = self.session(cancel)?;
        session.store = session.store.with_repo_facts(facts);
        Ok(session)
    }

    pub(crate) fn store_with_facts(
        &self,
        cancel: &CancelToken,
        facts: &provenant_confinement::worktrees::RepoFacts,
    ) -> Result<provenant_run::RunStore, FacadeError> {
        Ok(self.session_with_facts(cancel, facts)?.store)
    }

    /// Whether the node that admitted this launch's node floors it; see
    /// [`admitter_floors`].
    fn admitter_floors_launch(
        &self,
        task: &provenant_fabric_runtime::coordination::facade::SubmittedTask,
        attempt: Option<&provenant_fabric_runtime::graph::AttemptSpec>,
        cancel: &CancelToken,
    ) -> bool {
        let Some(admitter) = attempt.and_then(|spec| spec.admitted_by.as_deref()) else {
            return false;
        };
        let ctx = &self.factory.context;
        let graph = task
            .context
            .as_ref()
            .and_then(|context| context.graph_id.as_deref());
        let mut store = None;
        admitter_floors(
            admitter,
            || {
                provenant_fabric_runtime::graph::FileJournal::read_checkpoint(
                    &ctx.roots.state,
                    ctx.identity.project,
                    graph?,
                )
                .ok()
                .flatten()
            },
            &ctx.identity.host.to_string(),
            &mut |id| {
                store
                    .get_or_insert_with(|| self.read_session(cancel).ok())
                    .as_ref()
                    .is_some_and(|session| {
                        session
                            .store
                            .attempt_floors_children(id, &self.call(cancel))
                    })
            },
        )
    }

    pub(crate) fn read_session(
        &self,
        cancel: &CancelToken,
    ) -> Result<provenant_cli::run::Session, FacadeError> {
        let ctx = &self.factory.context;
        let context = provenant_run::ExecutionContext {
            state_root: ctx.roots.state.clone(),
            project_id: ctx.identity.project,
            actor_id: self.actor.unwrap_or(ctx.identity.inbox.actor),
            read_prompts: true,
        };
        let store = provenant_run::RunStore::open_read_only(&context, &self.call(cancel))
            .map_err(run_error)?
            .ok_or(FacadeError::NotFound)?
            .with_host(ctx.identity.host);
        Ok(provenant_cli::run::Session {
            store,
            context,
            chair: None,
        })
    }
    fn require_graph_control(
        &self,
        target: &AttemptTarget,
        cancel: &CancelToken,
    ) -> Result<(), FacadeError> {
        let record = self
            .read_session(cancel)?
            .service()
            .status_for_wait(target.attempt, &self.call(cancel))
            .map_err(run_error)?;
        require_graph_context(record.context.as_ref())
    }
    pub(crate) fn store(
        &self,
        cancel: &CancelToken,
    ) -> Result<provenant_run::RunStore, FacadeError> {
        Ok(self.session(cancel)?.store)
    }
    /// Run the shared launch path with this process's resolved roots.
    pub(crate) fn with_edge<T>(
        &self,
        action: impl FnOnce(&provenant_cli::run::Edge<'_>) -> Result<T, provenant_cli::run::Fail>,
    ) -> Result<T, FacadeError> {
        action(&provenant_cli::run::Edge {
            roots: &self.factory.context.roots,
            home: &self.factory.home,
            assets: &self.factory.assets,
            cwd: &self.factory.cwd,
        })
        .map_err(fail_error)
    }
    /// The attempt this owner just accepted or continued.
    pub(crate) fn receipt(
        &self,
        session: &provenant_cli::run::Session,
        operation_id: provenant_core::OperationId,
        attempt: &provenant_run::AttemptRecord,
        started: &[provenant_run::Started],
        call: &provenant_run::Request<'_>,
    ) -> Result<SubmissionReceipt, FacadeError> {
        // An uncertain handoff is reconciled by receipt lookup, never relaunched.
        if let Some(provenant_run::Started::Unknown { error, .. }) = started
            .iter()
            .find(|s| matches!(s, provenant_run::Started::Unknown { .. }))
        {
            let detail = provenant_records::diagnostic::safe_text(error);
            let code = provenant_records::warning::WarningCode("LAUNCH_UNKNOWN");
            provenant_records::warning::warn(provenant_records::warning::Warning::new(
                code,
                detail.clone(),
                provenant_records::warning::detected_source(code),
            ));
            return Err(FacadeError::LaunchUnknown {
                operation_id,
                detail: Some(detail.into()),
            });
        }
        let mut lanes = Vec::new();
        let mut after = 0;
        loop {
            let page = session
                .service()
                .lanes(
                    &provenant_run::LaneQuery {
                        targets: vec![attempt.attempt_id],
                        all: true,
                        limit: 100,
                        after,
                        newest_first: false,
                        owner: None,
                        unseen_after: None,
                    },
                    call,
                )
                .map_err(run_error)?;
            lanes.extend(page.lanes);
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        if let Some(refusal) = launch_refusal(started, &lanes) {
            return Err(refusal);
        }
        if started.is_empty()
            && session
                .store
                .operation(&operation_id, call)
                .map_err(run_error)?
                .is_some_and(|operation| operation.state == provenant_run::OperationState::Blocked)
        {
            return Err(FacadeError::DispatchRefused {
                fact: None,
                disk: None,
                reason: "dispatch remains blocked by retained custody; reconcile before retrying"
                    .into(),
            });
        }
        Ok(SubmissionReceipt {
            peer_graph: None,
            extra: Default::default(),
            worktree: None,
            operation_id,
            targets: lanes
                .iter()
                .map(|lane| AttemptTarget {
                    extra: Default::default(),
                    attempt: lane.attempt_id,
                    host: Some(self.factory.context.identity.host),
                })
                .collect(),
        })
    }
    /// A local attempt, or the forwarded answer for another host's attempt.
    pub(crate) fn remote(
        &self,
        target: &AttemptTarget,
        action: PeerAction,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<Option<PeerResult>, FacadeError> {
        match target.host {
            Some(host) if host != self.factory.context.identity.host => {
                if !self.allow_remote {
                    return Err(FacadeError::ConfinementRefused { resource: None });
                }
                self.peer(host, action, budget, cancel).map(Some)
            }
            _ => Ok(None),
        }
    }
    pub(crate) fn snapshot(
        &self,
        target: AttemptTarget,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<provenant_records::run::AttemptRecord, FacadeError> {
        let identity = &self.factory.context.identity;
        if target.host.is_some_and(|h| h != identity.host) {
            if !self.allow_remote {
                return Err(FacadeError::ConfinementRefused { resource: None });
            }
            let host = target.host.ok_or_else(|| FacadeError::field("host"))?;
            let attempt_id = target.attempt;
            return match self.peer(
                host,
                PeerAction::Run {
                    peer_subtree_after: None,
                    extra: Default::default(),
                    input: RunInput::Status {
                        extra: Default::default(),
                        target,
                    },
                },
                budget,
                cancel,
            )? {
                PeerResult::Run { data: value, .. } => match *value {
                    RunResult::Status { attempt, .. } if attempt.attempt_id == attempt_id => {
                        Ok(attempt)
                    }
                    _ => Err(FacadeError::StateCorrupt),
                },
                _ => Err(FacadeError::StateCorrupt),
            };
        }
        provenant_run::Service::new(&self.read_session(cancel)?.store)
            .status(
                target.attempt,
                &provenant_run::Request {
                    clock: &self.factory.clock,
                    cancel,
                },
            )
            .map_err(run_error)
    }
    pub(crate) fn snapshots_local(
        &self,
        targets: &[AttemptTarget],
        cancel: &CancelToken,
    ) -> Result<Vec<provenant_records::run::AttemptRecord>, FacadeError> {
        let host = self.factory.context.identity.host;
        if targets
            .iter()
            .any(|target| target.host.is_some_and(|target_host| target_host != host))
        {
            return Err(FacadeError::field("host"));
        }
        let session = self.read_session(cancel)?;
        let call = self.call(cancel);
        targets
            .iter()
            .map(|target| {
                let record = session
                    .service()
                    .status_for_wait(target.attempt, &call)
                    .map_err(run_error)?;
                Ok(record)
            })
            .collect()
    }
    /// This host's lanes for `PeerAction::Lanes`: active ones oldest first,
    /// or with `all` the newest retained ones.
    pub(crate) fn lanes_local(
        &self,
        all: bool,
        limit: u16,
        cancel: &CancelToken,
    ) -> Result<Vec<provenant_records::run::AttemptRecord>, FacadeError> {
        if !(1..=100).contains(&limit) {
            return Err(FacadeError::field("limit"));
        }
        let store = self.read_session(cancel)?.store;
        let page = provenant_run::Service::new(&store)
            .lanes_for_wait(
                &provenant_run::LaneQuery {
                    targets: Vec::new(),
                    all,
                    limit: u64::from(limit),
                    after: 0,
                    newest_first: all,
                    owner: None,
                    unseen_after: None,
                },
                &self.call(cancel),
            )
            .map_err(run_error)?;
        Ok(page.lanes)
    }
    /// The wait of each queued or starting lane among `targets`, for `PeerAction::LaneWaits`.
    pub(crate) fn waits_local(
        &self,
        targets: &[AttemptTarget],
        cancel: &CancelToken,
    ) -> Result<Vec<provenant_records::run::LaneWait>, FacadeError> {
        let lanes = self.snapshots_local(targets, cancel)?;
        let store = self.read_session(cancel)?.store;
        Ok(store.lane_waits(&lanes, &self.call(cancel)))
    }
    pub(crate) fn peer(
        &self,
        host: provenant_core::HostId,
        action: PeerAction,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<PeerResult, FacadeError> {
        self.factory
            .context
            .peer_with(
                &self.factory.executor,
                &self.factory.clock,
                host,
                action,
                budget,
                cancel,
            )
            .map_err(|failure| *failure.error)
    }
}
impl BinaryRunOwner<'_> {
    pub(crate) fn capabilities(&self) -> RunCapabilities {
        RunCapabilities {
            // Peer submission admits graph attempts even though the legacy
            // top-level run mutation tools have been removed.
            submit: true,
            list: true,
            status: true,
            wait: true,
            cancel: true,
            resume: false,
            output: true,
            events: true,
        }
    }
    /// Graph nodes use the same validated, sealed access grants as CLI lanes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit_with_access(
        &mut self,
        input: SubmitInput,
        budget: WaitBudget,
        cancel: &CancelToken,
        access: provenant_records::run::LaneAccessRequest,
        settlement_retry_limit: Option<u8>,
        attempt: Option<provenant_fabric_runtime::graph::AttemptSpec>,
        facts: &provenant_confinement::worktrees::RepoFacts,
        refusal: provenant_run::RefusalContext,
    ) -> Result<SubmissionReceipt, FacadeError> {
        self.launch_graph_attempt(
            input,
            budget,
            cancel,
            SubmissionPolicy {
                facts,
                access,
                settlement_retry_limit,
                attempt,
                refusal,
            },
        )
        .map_err(|error| scope_io(error, "submit"))
    }

    /// Read an accepted graph operation in the authenticated owner's namespace.
    pub(crate) fn retained_graph_receipt(
        &self,
        operation_id: &provenant_core::OperationId,
        cancel: &CancelToken,
    ) -> Result<Option<SubmissionReceipt>, FacadeError> {
        let session = match self.read_session(cancel) {
            Ok(session) => session,
            Err(FacadeError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let call = self.call(cancel);
        let Some(operation) = session
            .store
            .operation(operation_id, &call)
            .map_err(run_error)?
            .filter(|operation| {
                !matches!(
                    operation.state,
                    provenant_run::OperationState::Prepared
                        | provenant_run::OperationState::Refused
                )
            })
        else {
            return Ok(None);
        };
        let admitted = session
            .store
            .operation_attempt(&operation.operation_id, &call)
            .map_err(run_error)?;
        let request = session.store.request(admitted, &call).map_err(run_error)?;
        if request.task.context.as_ref().is_none_or(|context| {
            !context.graph_template_launch
                || context.graph_id.as_ref().is_none_or(|id| id.is_empty())
                || context.node_id.as_ref().is_none_or(|id| id.is_empty())
        }) {
            return Ok(None);
        }
        let page = session
            .service()
            .lanes(
                &provenant_run::LaneQuery {
                    targets: vec![admitted],
                    all: true,
                    limit: 100,
                    after: 0,
                    newest_first: false,
                    owner: None,
                    unseen_after: None,
                },
                &call,
            )
            .map_err(run_error)?;
        if page.lanes.is_empty() {
            return Ok(None);
        }
        Ok(Some(SubmissionReceipt {
            peer_graph: None,
            extra: Default::default(),
            operation_id: operation_id.clone(),
            worktree: None,
            targets: page
                .lanes
                .into_iter()
                .map(|attempt| AttemptTarget {
                    extra: Default::default(),
                    host: Some(self.factory.context.identity.host),
                    attempt: attempt.attempt_id,
                })
                .collect(),
        }))
    }

    #[allow(clippy::disallowed_methods)] // Translate the caller's remaining wait to the launcher's deadline.
    fn launch_graph_attempt(
        &mut self,
        input: SubmitInput,
        budget: WaitBudget,
        cancel: &CancelToken,
        policy: SubmissionPolicy<'_>,
    ) -> Result<SubmissionReceipt, FacadeError> {
        use provenant_cli::run::{Submission, Submitted, worktree_access};
        let SubmissionPolicy {
            facts,
            access,
            settlement_retry_limit,
            mut attempt,
            refusal,
        } = policy;
        let SubmitInput::Submit {
            operation_id,
            origin_work_key,
            task,
            knobs,
            host,
            ..
        } = input;
        if task
            .context
            .as_ref()
            .is_none_or(|context| context.graph_id.is_none() || context.node_id.is_none())
        {
            let invalid =
                || FacadeError::invalid(InvalidInputDetail::Field("graph context".into()));
            let session = match self.read_session(cancel) {
                Ok(session) => session,
                Err(FacadeError::NotFound) => return Err(invalid()),
                Err(error) => return Err(error),
            };
            let call = self.call(cancel);
            let retained = session
                .store
                .operation(&operation_id, &call)
                .map_err(run_error)?;
            if retained.is_none_or(|operation| {
                matches!(operation.state, provenant_run::OperationState::Prepared)
            }) {
                return Err(invalid());
            }
            // An accepted pre-cutover operation may have no context. The sealed
            // request digest below still rejects any change to its launch inputs.
        }
        // Replays use sealed admission facts, never a fresh checkpoint lookup.
        let floored = !attempt.as_ref().is_some_and(|spec| spec.policy_sealed)
            && self.admitter_floors_launch(&task, attempt.as_ref(), cancel);
        let spec = attempt.get_or_insert_with(Default::default);
        spec.parent_sandboxed |= floored;
        let directory = task
            .worktree
            .as_deref()
            .map(Path::new)
            .or_else(|| spec.directory.as_deref().map(Path::new))
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.factory.cwd.clone());
        provenant_cli::run::seal_launch_policy(
            spec,
            &directory,
            &task.prompt,
            &access,
            task.base.as_deref(),
            task.head.as_deref(),
        )
        .map_err(fail_error)?;
        if let Some(host) = host.filter(|host| *host != self.factory.context.identity.host) {
            // A peer-owned writer carries only a branch and a base ref. It
            // never carries a caller path or a host filesystem grant.
            let caller_path = task
                .worktree
                .as_deref()
                .is_some_and(|path| !path.is_empty());
            let peer_writer = task.access
                == provenant_fabric_runtime::graph::AccessMode::WorktreeWrite
                && !caller_path
                && task.new_worktree.is_some();
            if !self.allow_remote
                || (task.access != provenant_fabric_runtime::graph::AccessMode::ReadOnly
                    && !peer_writer)
                || caller_path
            {
                return Err(FacadeError::ConfinementRefused { resource: None });
            }
            // Filesystem grants belong to this machine. The peer binds its own
            // source checkout and never accepts caller-supplied absolute paths.
            if !access.attachments.is_empty()
                || !access.read_roots.is_empty()
                || !access.write_roots.is_empty()
                || access.database_ipc
                || access.inputs_root.is_some()
                || access.source_live
            {
                return Err(FacadeError::ConfinementRefused { resource: None });
            }
            // A cross-host launch carries only the peer-bound projection. It
            // omits host-local paths (`directory`, `policy_inputs`,
            // `write_roots`) and arbitrary extension state by construction, so
            // no sender checkout or input file can reach the receiver (#3744).
            let mut attempt = attempt.unwrap_or_default().peer_bound();
            attempt.parent_sandboxed |= floored;
            // Local admission stamps graph provenance from this host's work
            // key. That stamp is not evidence on the wire: the peer refuses a
            // caller-supplied flag and restamps after authenticating the
            // graph envelope.
            let mut task = task;
            if let Some(context) = task.context.as_mut() {
                context.graph_template_launch = false;
            }
            let graph_context = provenant_fabric_runtime::hosts::GraphSubmitContext {
                launch_actor: self
                    .actor
                    .unwrap_or(self.factory.context.identity.inbox.actor),
                attempt,
                retry_limit: settlement_retry_limit,
                network: access.network,
            };
            let input = Box::new(SubmitInput::Submit {
                extra: Default::default(),
                origin_work_key: Some(origin_work_key.ok_or(FacadeError::StateCorrupt)?),
                operation_id: operation_id.clone(),
                task,
                knobs,
                host: None,
            });
            return match self.peer(
                host,
                PeerAction::Submit {
                    extra: Default::default(),
                    graph_context: Box::new(graph_context),
                    input,
                },
                budget,
                cancel,
            )? {
                PeerResult::Submitted { data, .. }
                    if data.operation_id == operation_id
                        && data.worktree.is_none()
                        && !data.targets.is_empty()
                        && data.targets.iter().all(|target| target.host == Some(host)) =>
                {
                    Ok(data)
                }
                _ => Err(FacadeError::StateCorrupt),
            };
        }
        // Graph worktree and placement are resolved before the sealed attempt reaches this owner.
        if host.is_some_and(|host| host != self.factory.context.identity.host)
            || task.new_worktree.is_some()
        {
            return Err(FacadeError::invalid(InvalidInputDetail::Field(
                "attempt placement".into(),
            )));
        }
        let launch_directory = task
            .worktree
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .map(Path::to_path_buf)
            .or_else(|| {
                attempt
                    .as_ref()
                    .and_then(|spec| spec.directory.as_deref())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| self.factory.cwd.clone());
        // Keep the assembled task off the launch frame: a debug build copies
        // this large value into every temporary on the submit path (#3542).
        let submitted = Box::new({
            worktree_access(
                task.access == provenant_fabric_runtime::graph::AccessMode::WorktreeWrite,
                false,
                task.worktree.as_deref().map(Path::new),
            )
            .map_err(fail_error)?;
            Submitted {
                attempt: {
                    let mut spec = attempt.clone().unwrap_or_else(|| {
                        provenant_fabric_runtime::graph::AttemptSpec {
                            account: task.account,
                            build_heavy: task.build_heavy,
                            ..Default::default()
                        }
                    });
                    spec.parent_sandboxed |= floored;
                    spec
                },
                require_skill_location: task.require_skill_location,
                settlement_retry_limit,
                context: task.context,
                base: task.base,
                fixture: task.fixture,
                pinned_base: None,
                head: task.head,
                source_head: task.source_head,
                prompt: task.prompt,
                title: task.title,
                route: task.route,
                provider_timeout: task.timeout_seconds,
                delivery_id: task.delivery_id,
                deliver: task.deliver,
                worktree: task.worktree.map(PathBuf::from),
                access: access.clone(),
            }
        });
        let session = self.session_with_facts(cancel, facts)?;
        let call = self.call(cancel);
        let mut host_launch = match &self.factory.host_launch {
            Some(host) => host.clone(),
            None => super::settlement::recovery_launch(
                self.factory.context.roots.state.as_path(),
                &self.factory.cwd,
            )
            .map_err(|_| FacadeError::io("resolve host graph launch context"))?,
        };
        if let Some(graph_id) = submitted
            .context
            .as_ref()
            .and_then(|context| context.graph_id.as_deref())
        {
            restore_graph_lane_path(self.factory, graph_id, &mut host_launch)?;
        }
        host_launch.graph_directory = Some(self.factory.cwd.clone());
        host_launch.cwd = launch_directory.clone();
        let submission = self.with_edge(|edge| {
            let selected_edge = provenant_cli::run::Edge {
                roots: edge.roots,
                home: edge.home,
                assets: edge.assets,
                cwd: &launch_directory,
            };
            let submitted = provenant_cli::run::submit_with_host_for_refusal(
                &session,
                &selected_edge,
                Submission {
                    chair: self.chair.clone(),
                    operation_id: operation_id.clone(),
                    task: *submitted,
                    knobs,
                },
                &call,
                Some(&host_launch),
                Some(
                    std::time::Instant::now()
                        + std::time::Duration::from_micros(
                            budget.remaining(self.factory.clock.mono_now()).as_micros(),
                        ),
                ),
                refusal,
            );
            recover_accepted_launch(&session, &operation_id, &call, submitted)
        });
        if submission.is_err()
            && crate::settlement::post_operation_refusal(
                &operation_id,
                &self.factory.context,
                &session.store,
                &call,
            )
            .is_err()
        {
            provenant_records::warning::warn(
                provenant_records::warning::Warning::new(
                    provenant_records::warning::REFUSAL_NOTICE_UNDELIVERED,
                    "refusal notice could not be delivered; inspect the chair binding and notice configuration",
                 provenant_records::warning::detected_source(provenant_records::warning::REFUSAL_NOTICE_UNDELIVERED))
                .repair("run `provenant reconcile`"),
            );
        }
        let (admitted, started) = submission?;
        self.receipt(&session, operation_id, &admitted, &started, &call)
    }
    pub(crate) fn output(
        &mut self,
        input: OutputInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<OutputResult, FacadeError> {
        self.output_with_projection(input, budget, cancel, false)
    }

    /// Read output for peer serialization. The same typed owner that projects
    /// status rows removes local repair details before they reach the peer.
    pub(crate) fn output_for_peer(
        &mut self,
        input: OutputInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<OutputResult, FacadeError> {
        self.output_with_projection(input, budget, cancel, true)
    }

    fn output_with_projection(
        &mut self,
        input: OutputInput,
        budget: WaitBudget,
        cancel: &CancelToken,
        peer_output: bool,
    ) -> Result<OutputResult, FacadeError> {
        let target = match &input {
            OutputInput::Read { target, .. } | OutputInput::Fetch { target, .. } => target.clone(),
        };
        if let Some(answer) = self.remote(
            &target,
            PeerAction::Output {
                extra: Default::default(),
                audience: provenant_fabric_runtime::hosts::OutputAudience::PeerPublication,
                input: input.clone(),
            },
            budget,
            cancel,
        )? {
            return match answer {
                PeerResult::Output { data: value, .. } => Ok(*value),
                _ => Err(FacadeError::StateCorrupt),
            };
        }
        let session = self.read_session(cancel)?;
        let call = self.call(cancel);
        let record = session
            .service()
            .status(target.attempt, &call)
            .map_err(run_error)?;
        let mut row = output_lane_row(
            &record,
            session.context.state_root.as_path(),
            self.factory.clock.wall_now().ok(),
            peer_output,
        );
        row.host = target.host.map(|host| host.to_string());
        row.provider_seconds = provenant_records::wire::provider_seconds(record.provider_ms);
        let state = row.state.clone();
        let reason = row.reason.clone();
        let fields: provenant_records::ExtraFields = serde_json::from_value(
            serde_json::to_value(row).map_err(|_| FacadeError::StateCorrupt)?,
        )
        .map_err(|_| FacadeError::StateCorrupt)?;
        let mut chunk_fields = fields.clone();
        chunk_fields.remove("state");
        chunk_fields.remove("reason");
        let digest = |chunk: &provenant_run::OutputChunk| {
            provenant_core::Digest::from_bytes(*chunk.digest.bytes())
        };
        match input {
            OutputInput::Read {
                part,
                offset,
                max_bytes,
                ..
            } => {
                if matches!(part, OutputPart::Events) {
                    let mut events = session
                        .service()
                        .events(offset, 64, Some(record.attempt_id), &call)
                        .map_err(run_error)?;
                    let eof = events.len() < 64;
                    // Trim the page, never an event, so a caller can page on.
                    let kept = events_within(&events, max_bytes)?;
                    if kept == 0 && !events.is_empty() {
                        return Err(FacadeError::OutputTooLarge);
                    }
                    let eof = eof && kept == events.len();
                    events.truncate(kept);
                    let next_offset = events.last().map_or(offset, |event| event.sequence);
                    let bytes =
                        serde_json::to_vec(&events).map_err(|_| FacadeError::StateCorrupt)?;
                    if bytes.len() as u64 > max_bytes {
                        return Err(FacadeError::OutputTooLarge);
                    }
                    return Ok(OutputResult::Chunk {
                        peer: Default::default(),
                        length: None,
                        planner_fallback: None,
                        extra: chunk_fields,
                        target,
                        part,
                        state,
                        reason,
                        offset,
                        next_offset,
                        eof,
                        digest: provenant_core::Digest::from_bytes(
                            *provenant_records::CanonicalV1::file_digest(&bytes).bytes(),
                        ),
                        bytes: OutputBytes::from_bytes(bytes),
                    });
                }
                let artifact = match part {
                    OutputPart::Result => provenant_run::ArtifactPart::Result,
                    OutputPart::Prompt => provenant_run::ArtifactPart::Prompt,
                    OutputPart::Stderr => provenant_run::ArtifactPart::Stderr,
                    OutputPart::Events => return Err(FacadeError::field("part")),
                };
                let mut chunk = session
                    .service()
                    .output(
                        record.attempt_id,
                        artifact,
                        provenant_run::ByteRange { offset, max_bytes },
                        &call,
                    )
                    .map_err(run_error)?;
                provenant_cli::run::align_utf8_tail(&mut chunk);
                // The serving side reads its own graph, so `output --host` can
                // name the planner fallback it recorded.
                let output_length = chunk.len;
                let planner_fallback = if matches!(part, OutputPart::Result) {
                    provenant_cli::run::planner_fallback_reason(
                        &self.factory.context.roots.state,
                        session.context.project_id,
                        &record,
                    )
                } else {
                    None
                };
                Ok(OutputResult::Chunk {
                    peer: Default::default(),
                    length: Some(output_length),
                    planner_fallback,
                    extra: chunk_fields,
                    target,
                    part,
                    state,
                    reason,
                    offset: chunk.offset,
                    next_offset: chunk.next_offset,
                    eof: chunk.eof,
                    digest: digest(&chunk),
                    bytes: OutputBytes::from_bytes(chunk.bytes),
                })
            }
            OutputInput::Fetch {
                artifact,
                max_bytes,
                ..
            } => {
                // Only the attempt's own bound result is fetchable.
                let bound = record.result.as_ref().ok_or(FacadeError::NotFound)?;
                if artifact.path != bound.path || artifact.digest.is_some_and(|d| d != bound.digest)
                {
                    return Err(FacadeError::NotFound);
                }
                // A fetch returns the whole artifact or refuses; the reader
                // pages at 64 KiB, below Fabric's fetch limit.
                let mut bytes = Vec::new();
                loop {
                    let chunk = session
                        .service()
                        .output(
                            record.attempt_id,
                            provenant_run::ArtifactPart::Result,
                            provenant_run::ByteRange {
                                offset: bytes.len() as u64,
                                max_bytes: provenant_records::run::OUTPUT_LIMIT,
                            },
                            &call,
                        )
                        .map_err(run_error)?;
                    if chunk.len > max_bytes {
                        return Err(FacadeError::OutputTooLarge);
                    }
                    bytes.extend_from_slice(&chunk.bytes);
                    if chunk.eof {
                        return Ok(OutputResult::Artifact {
                            peer: Default::default(),
                            length: Some(chunk.len),
                            planner_fallback: None,
                            extra: fields,
                            target,
                            artifact,
                            digest: digest(&chunk),
                            bytes: OutputBytes::from_bytes(bytes),
                        });
                    }
                }
            }
        }
    }
    pub(crate) fn run(
        &mut self,
        input: RunInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<RunResult, FacadeError> {
        match input {
            RunInput::Status { target, .. } => {
                if let Some(response) = self.remote(
                    &target,
                    PeerAction::Run {
                        peer_subtree_after: None,
                        extra: Default::default(),
                        input: RunInput::Status {
                            extra: Default::default(),
                            target: target.clone(),
                        },
                    },
                    budget,
                    cancel,
                )? {
                    return match response {
                        PeerResult::Run { data, .. } => {
                            if matches!(&*data, RunResult::Status { attempt, .. }
                                if attempt.attempt_id == target.attempt)
                            {
                                Ok(*data)
                            } else {
                                Err(FacadeError::StateCorrupt)
                            }
                        }
                        _ => Err(FacadeError::StateCorrupt),
                    };
                }
                let attempt = self.snapshot(target, budget, cancel)?;
                let store = self.store(cancel)?;
                let waits = store.lane_waits(std::slice::from_ref(&attempt), &self.call(cancel));
                // A caller on another host cannot observe this host's writers.
                // Relay our own bounded observation with the record so the
                // launching host reports the same presence we do, instead of
                // guessing from the age of relayed output events.
                let presence = provenant_cli::run::relayed_presence(
                    self.factory.context.roots.state.as_path(),
                    &attempt,
                );
                Ok(RunResult::Status {
                    extra: Default::default(),
                    presence,
                    lane_waits: waits,
                    attempt,
                })
            }
            RunInput::Wait {
                targets,
                condition,
                wait_seconds,
                ..
            } => {
                let requested = WaitBudget::new(
                    self.factory.clock.mono_now(),
                    provenant_core::DurationMicros::from_micros(
                        wait_seconds
                            .checked_mul(1_000_000)
                            .ok_or_else(|| FacadeError::field("wait_seconds"))?,
                    ),
                    provenant_core::WaitTransport::Cli,
                )
                .map_err(|_| FacadeError::field("wait_seconds"))?;
                let budget =
                    if requested.deadline().as_mono_time() < budget.deadline().as_mono_time() {
                        requested
                    } else {
                        budget
                    };
                if !(1..=100).contains(&targets.len()) {
                    return Err(FacadeError::field("targets"));
                }
                let local_host = self.factory.context.identity.host;
                let mut local_indices = Vec::new();
                let mut remote_batches = std::collections::BTreeMap::new();
                for (index, target) in targets.iter().enumerate() {
                    match target.host {
                        Some(host) if host != local_host => {
                            remote_batches
                                .entry(host)
                                .or_insert_with(Vec::new)
                                .push((index, target.clone()));
                        }
                        _ => local_indices.push(index),
                    }
                }
                if !self.allow_remote && !remote_batches.is_empty() {
                    return Err(FacadeError::ConfinementRefused { resource: None });
                }
                let cadence = crate::status_wait::local_cadence(&self.factory.context.roots)?;
                let local_session = if local_indices.is_empty() {
                    None
                } else {
                    Some(self.read_session(cancel)?)
                };
                let local_call = self.call(cancel);
                // Subscribe once before the first target read. A settlement
                // during registration or the first read remains observable.
                let mut journal = crate::event_delivery::Journal::for_project(
                    self.factory.context.roots.clone(),
                    self.factory.context.identity.project,
                )
                .ok();
                let event_paths = if journal.is_some() {
                    // Each target's own wake file, so other lanes' observations stay quiet.
                    provenant_os::changes::observed::watched(
                        self.factory.context.roots.state.as_path(),
                        &local_indices
                            .iter()
                            .map(|index| {
                                provenant_os::changes::observed::attempt(targets[*index].attempt)
                            })
                            .collect::<Vec<_>>(),
                    )
                } else {
                    local_session
                        .as_ref()
                        .map(|session| session.store.observation_paths())
                        .unwrap_or_default()
                };
                let mut last_local_reconcile = self.factory.clock.mono_now();
                let mut observation =
                    crate::status_wait::LocalObservation::subscribe(&event_paths, cadence);
                let remote_pending = !remote_batches.is_empty();
                let observation_report = |observation: &crate::status_wait::LocalObservation| {
                    Some(observation.report(remote_pending))
                };
                // SQLite events can precede commit visibility and the shared
                // hint is lossy under contention; deadline results get one final
                // committed read from the owning store.
                let refresh_local = |attempts: &mut [provenant_records::run::AttemptRecord]| {
                    if let Some(session) = &local_session {
                        for index in &local_indices {
                            attempts[*index] = session
                                .store
                                .record(targets[*index].attempt, &local_call)
                                .map_err(run_error)?;
                        }
                    }
                    Ok::<(), FacadeError>(())
                };
                let mut last_attempts = None;
                let mut observed_attempts: Vec<Option<provenant_records::run::AttemptRecord>> =
                    std::iter::repeat_with(|| None)
                        .take(targets.len())
                        .collect();
                let mut read_local = !local_indices.is_empty();
                let mut read_remote = !remote_batches.is_empty();
                let interval_micros = observation.interval().as_micros() as u64;
                let mut next_remote_poll = self
                    .factory
                    .clock
                    .mono_now()
                    .checked_add(provenant_core::DurationMicros::from_micros(interval_micros))
                    .map_err(|_| FacadeError::io("wait pacing clock"))?;
                loop {
                    if cancel.is_cancelled() {
                        return Err(FacadeError::Cancelled);
                    }
                    if budget.remaining(self.factory.clock.mono_now()).as_micros() == 0
                        && !(budget.is_nonblocking() && last_attempts.is_none())
                    {
                        if let Some(attempts) = last_attempts {
                            return provenant_fabric_runtime::runs::finish_wait_snapshot(
                                condition,
                                attempts,
                                true,
                                observation_report(&observation),
                                refresh_local,
                            );
                        }
                        return Err(FacadeError::Timeout);
                    }
                    if read_local {
                        last_local_reconcile = self.factory.clock.mono_now();
                        let Some(session) = &local_session else {
                            return Err(FacadeError::StateCorrupt);
                        };
                        for index in &local_indices {
                            observed_attempts[*index] = Some(
                                session
                                    .store
                                    .record(targets[*index].attempt, &local_call)
                                    .map_err(run_error)?,
                            );
                        }
                        read_local = false;
                    }
                    if read_remote {
                        for (host, batch) in &remote_batches {
                            let requested = batch
                                .iter()
                                .map(|(_, target)| target.clone())
                                .collect::<Vec<_>>();
                            let result = match self.peer(
                                *host,
                                PeerAction::RunStatuses {
                                    extra: Default::default(),
                                    targets: requested,
                                },
                                budget,
                                cancel,
                            ) {
                                Ok(result) => result,
                                // A poll cut short by the wait's own deadline is a
                                // timed-out wait, not an unavailable peer.
                                Err(error) => {
                                    let expired =
                                        budget.remaining(self.factory.clock.mono_now()).as_micros()
                                            == 0;
                                    return match last_attempts {
                                        Some(attempts) if expired => {
                                            provenant_fabric_runtime::runs::finish_wait_snapshot(
                                                condition,
                                                attempts,
                                                true,
                                                observation_report(&observation),
                                                refresh_local,
                                            )
                                        }
                                        None if expired => Err(FacadeError::Timeout),
                                        _ => Err(error),
                                    };
                                }
                            };
                            let PeerResult::RunStatuses { data: records, .. } = result else {
                                return Err(FacadeError::StateCorrupt);
                            };
                            if records.len() != batch.len() {
                                return Err(FacadeError::StateCorrupt);
                            }
                            for ((index, target), record) in batch.iter().zip(records) {
                                if record.attempt_id != target.attempt {
                                    return Err(FacadeError::StateCorrupt);
                                }
                                observed_attempts[*index] = Some(record);
                            }
                        }
                        read_remote = false;
                        next_remote_poll = self
                            .factory
                            .clock
                            .mono_now()
                            .checked_add(provenant_core::DurationMicros::from_micros(
                                interval_micros,
                            ))
                            .map_err(|_| FacadeError::io("wait pacing clock"))?;
                    }
                    let attempts = observed_attempts
                        .iter()
                        .cloned()
                        .collect::<Option<Vec<_>>>()
                        .ok_or(FacadeError::StateCorrupt)?;
                    let satisfied = provenant_fabric_runtime::runs::wait_satisfied(
                        condition,
                        attempts.iter().map(|record| &record.state),
                    );
                    let timed_out =
                        budget.remaining(self.factory.clock.mono_now()).as_micros() == 0;
                    if satisfied || timed_out {
                        return provenant_fabric_runtime::runs::finish_wait_snapshot(
                            condition,
                            attempts,
                            timed_out,
                            observation_report(&observation),
                            refresh_local,
                        );
                    }
                    last_attempts = Some(attempts);

                    let remaining = std::time::Duration::from_micros(
                        budget.remaining(self.factory.clock.mono_now()).as_micros(),
                    );
                    let until_remote = if remote_batches.is_empty() {
                        remaining
                    } else {
                        std::time::Duration::from_micros(
                            next_remote_poll
                                .as_micros()
                                .saturating_sub(self.factory.clock.mono_now().as_micros()),
                        )
                    };
                    let gap_left = 60_000_000_u64.saturating_sub(
                        self.factory
                            .clock
                            .mono_now()
                            .as_micros()
                            .saturating_sub(last_local_reconcile.as_micros()),
                    );
                    let maximum = remaining
                        .min(until_remote)
                        .min(std::time::Duration::from_micros(gap_left));
                    let wake = observation
                        .wait(maximum, cancel, &self.factory.clock)
                        .map_err(|_| FacadeError::io("wait pacing clock"))?;
                    match wake {
                        crate::status_wait::ObservationWake::Changed
                        | crate::status_wait::ObservationWake::Woken => {
                            read_local = !local_indices.is_empty()
                                && match journal.as_mut().map(|source| source.drain_attempts()) {
                                    Some(Ok(changed)) => local_indices
                                        .iter()
                                        .any(|index| changed.contains(&targets[*index].attempt)),
                                    _ => {
                                        journal = None;
                                        true
                                    }
                                };
                        }
                        crate::status_wait::ObservationWake::PacedFallback => {
                            read_local = !local_indices.is_empty();
                            read_remote = !remote_batches.is_empty();
                        }
                        crate::status_wait::ObservationWake::NativeTimeout => {}
                        crate::status_wait::ObservationWake::Cancelled => {
                            return Err(FacadeError::Cancelled);
                        }
                    }
                    if self
                        .factory
                        .clock
                        .mono_now()
                        .as_micros()
                        .saturating_sub(last_local_reconcile.as_micros())
                        >= 60_000_000
                    {
                        read_local = !local_indices.is_empty();
                        last_local_reconcile = self.factory.clock.mono_now();
                    }
                    if !remote_batches.is_empty()
                        && self.factory.clock.mono_now() >= next_remote_poll
                    {
                        read_remote = true;
                    }
                }
            }
            RunInput::Cancel {
                ref target,
                ref operation_id,
                ..
            } => {
                if self.factory.context.in_lane
                    && target
                        .host
                        .is_some_and(|host| host != self.factory.context.identity.host)
                {
                    return Err(FacadeError::LaneCoordinationRefused);
                }
                if let Some(answer) = self.remote(
                    target,
                    PeerAction::Run {
                        peer_subtree_after: None,
                        extra: Default::default(),
                        input: input.clone(),
                    },
                    budget,
                    cancel,
                )? {
                    return match answer {
                        PeerResult::Run { data: value, .. }
                            if matches!(&*value, RunResult::Cancel { attempt, .. }
                                if attempt.attempt_id == target.attempt) =>
                        {
                            Ok(*value)
                        }
                        _ => Err(FacadeError::StateCorrupt),
                    };
                }
                self.require_graph_control(target, cancel)?;
                let store = self.store(cancel)?;
                let call = self.call(cancel);
                let reason = format!("cancelled by Fabric operation {operation_id}");
                let service = provenant_run::Service::new(&store);
                let (_cancelled_attempt, receipt) = store
                    .cancel_graph(target.attempt, &reason, &call)
                    .map_err(run_error)?;
                // Without a launch summary nothing was asked to stop.
                if let provenant_run::CancelReceipt::Unobservable { .. } = receipt {
                    return Err(FacadeError::LaunchUnknown {
                        detail: None,
                        operation_id: operation_id.clone(),
                    });
                }
                Ok(RunResult::Cancel {
                    extra: Default::default(),
                    // Keep the graph operation's target identity stable for
                    // peer replay; cancel_graph routes the stop to the
                    // validated current leaf when admission already won.
                    attempt: service.status(target.attempt, &call).map_err(run_error)?,
                })
            }
            RunInput::Resume { .. } => Err(FacadeError::invalid(InvalidInputDetail::Field(
                "retry requires a graph target".into(),
            ))),
            RunInput::List { after, limit, .. } => {
                if !(1..=100).contains(&limit) {
                    return Err(FacadeError::field("limit"));
                }
                let host = self.factory.context.identity.host;
                if after
                    .as_ref()
                    .and_then(|target| target.host)
                    .is_some_and(|cursor_host| cursor_host != host)
                {
                    return Err(FacadeError::OwnerUnavailable);
                }
                let store = match self.read_session(cancel) {
                    Ok(session) => session.store,
                    Err(FacadeError::NotFound) if after.is_none() => {
                        return Ok(RunResult::List {
                            extra: Default::default(),
                            page: AttemptPage {
                                extra: Default::default(),
                                items: Vec::new(),
                                next_after: None,
                                truncated: false,
                            },
                        });
                    }
                    Err(error) => return Err(error),
                };
                let call = self.call(cancel);
                let after_sequence = after
                    .as_ref()
                    .map(|target| {
                        store
                            .attempt_sequence(target.attempt, &call)
                            .map_err(run_error)
                    })
                    .transpose()?
                    .unwrap_or(0);
                let page = provenant_run::Service::new(&store)
                    .lanes(
                        &provenant_run::LaneQuery {
                            targets: Vec::new(),
                            all: true,
                            limit: u64::from(limit),
                            after: after_sequence,
                            newest_first: true,
                            owner: None,
                            unseen_after: None,
                        },
                        &call,
                    )
                    .map_err(run_error)?;
                let truncated = page.next.is_some();
                let next_after = if truncated {
                    page.lanes.last().map(|lane| AttemptTarget {
                        extra: Default::default(),
                        attempt: lane.attempt_id,
                        host: Some(host),
                    })
                } else {
                    None
                };
                let items = page
                    .lanes
                    .into_iter()
                    .map(provenant_fabric_runtime::runs::AttemptSummary::from)
                    .collect();
                Ok(RunResult::List {
                    extra: Default::default(),
                    page: AttemptPage {
                        extra: Default::default(),
                        items,
                        next_after,
                        truncated,
                    },
                })
            }
        }
    }
    pub(crate) fn events(
        &mut self,
        after: u64,
        limit: u16,
        cancel: &CancelToken,
    ) -> Result<RunEventsPage, FacadeError> {
        if !(1..=64).contains(&limit) {
            return Err(FacadeError::field("limit"));
        }
        let store = match self.read_session(cancel) {
            Ok(session) => session.store,
            // Coordination can have events before the first graph is launched.
            // Reading them must neither require nor create an execution store.
            Err(FacadeError::NotFound) => {
                return Ok(RunEventsPage {
                    extra: Default::default(),
                    items: Vec::new(),
                    cursor: after,
                    truncated: false,
                });
            }
            Err(error) => return Err(error),
        };
        let call = provenant_run::Request {
            clock: &self.factory.clock,
            cancel,
        };
        let requested = usize::from(limit).saturating_add(1).min(64);
        let mut items = provenant_run::Service::new(&store)
            .events(after, requested, None, &call)
            .map_err(run_error)?;
        let truncated = if limit < 64 {
            items.len() > usize::from(limit)
        } else if items.len() == 64 {
            let cursor = items.last().map_or(after, |event| event.sequence);
            !provenant_run::Service::new(&store)
                .events(cursor, 1, None, &call)
                .map_err(run_error)?
                .is_empty()
        } else {
            false
        };
        items.truncate(usize::from(limit));
        let cursor = items.last().map_or(after, |event| event.sequence);
        Ok(RunEventsPage {
            extra: Default::default(),
            items,
            cursor,
            truncated,
        })
    }
}

fn require_graph_context(
    context: Option<&provenant_records::run::WorkContext>,
) -> Result<(), FacadeError> {
    if context.is_some_and(|context| context.graph_id.is_some() && context.node_id.is_some()) {
        Ok(())
    } else {
        Err(FacadeError::invalid(InvalidInputDetail::Field(
            "retained non-graph lanes are read-only".into(),
        )))
    }
}

/// Whether the lane of `admitter`, the node whose lane or plan admitted the
/// node being launched, has sealed user-enabled sandbox evidence. Missing
/// evidence does not invent an enabled sandbox; peers carry the host-sealed
/// parent flag alongside the launch.
pub(crate) fn admitter_floors(
    admitter: &str,
    checkpoint: impl FnOnce() -> Option<provenant_fabric_runtime::graph::GraphCheckpoint>,
    local_host: &str,
    floors: &mut dyn FnMut(provenant_core::AttemptId) -> bool,
) -> bool {
    let Some(checkpoint) = checkpoint() else {
        return false;
    };
    let mut references = checkpoint
        .nodes
        .iter()
        .filter(|row| row.id == admitter)
        .flat_map(|row| row.recorded_attempts())
        .filter_map(|row| row.attempt_ref.as_deref())
        .peekable();
    if references.peek().is_none() {
        return false;
    }
    references.any(|reference| {
        match reference
            .split_once('/')
            .filter(|(host, _)| *host == local_host)
            .and_then(|(_, id)| id.parse::<provenant_core::AttemptId>().ok())
        {
            Some(id) => floors(id),
            None => false,
        }
    })
}

#[cfg(test)]
#[allow(
    unused_imports,
    reason = "the custom worktree driver omits libtest functions"
)]
mod graph_control_tests {
    use super::*;
    #[test]
    fn admission_requires_user_enabled_sandbox_evidence() {
        let open = provenant_core::AttemptId::from_bytes([1; 16]);
        let closed = provenant_core::AttemptId::from_bytes([2; 16]);
        let checkpoint = |reference: String| {
            move || {
                serde_json::from_value(serde_json::json!({
                    "schema_version":2,"graph_id":"g","plan_digest":"fixture",
                    "nodes":[
                        {"id":"composite","state":"running","attempts":[]},
                        {"id":"lane","state":"running","attempts":[{
                            "key":{"graph_id":"g","node_id":"lane","route_index":0, "attempt": 1},
                            "launched":true,"route":{"alias":"junior"},"state":"running",
                            "attempt_ref":reference,"launch_actor":"fixture"}]},
                    ]
                }))
                .ok()
            }
        };
        let mut lookup = |id| id == closed;
        let local = |id: provenant_core::AttemptId| format!("host/{id}");
        assert!(!admitter_floors(
            "lane",
            checkpoint(local(open)),
            "host",
            &mut lookup
        ));
        assert!(admitter_floors(
            "lane",
            checkpoint(local(closed)),
            "host",
            &mut lookup
        ));
        // Missing evidence cannot turn optional sandboxing on. A peer's
        // host-sealed floor travels on AttemptSpec instead.
        assert!(!admitter_floors(
            "lane",
            checkpoint(format!("peer/{open}")),
            "host",
            &mut lookup
        ));
        assert!(!admitter_floors("lane", || None, "host", &mut lookup));
        assert!(!admitter_floors(
            "composite",
            checkpoint(local(open)),
            "host",
            &mut lookup
        ));
    }
    #[test]
    fn blocked_launches_refuse_without_echoing_untrusted_text() {
        let attempt = provenant_core::AttemptId::from_bytes([7; 16]);
        let blocked = provenant_run::Started::Blocked {
            attempt,
            error: "untrusted preparation text".into(),
        };
        let Some(FacadeError::DispatchRefused { reason, .. }) = launch_refusal(&[blocked], &[])
        else {
            panic!("retained custody must refuse the launch");
        };
        assert!(reason.contains(&attempt.to_string()));
        assert!(reason.contains("retained custody"));
        assert!(!reason.contains("untrusted preparation text"));
        assert!(launch_refusal(&[], &[]).is_none());
        assert!(
            launch_refusal(
                &[
                    provenant_run::Started::Launched(attempt),
                    provenant_run::Started::Blocked {
                        attempt,
                        error: "blocked".into()
                    },
                ],
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn retained_attempts_require_graph_context_before_controls() {
        assert!(require_graph_context(None).is_err());
        let mut context = provenant_records::run::WorkContext::default();
        assert!(require_graph_context(Some(&context)).is_err());
        context.graph_id = Some("graph".into());
        assert!(require_graph_context(Some(&context)).is_err());
        context.node_id = Some("task".into());
        assert!(require_graph_context(Some(&context)).is_ok());
    }
}

#[cfg(test)]
#[allow(
    unused_imports,
    reason = "included command-edge targets compile tests without the test harness"
)]
mod facade_kind_tests {
    use super::*;
    use provenant_run::ErrorKind as E;

    #[test]
    // Spec: docs/specs/cli.md#each-refusal-has-a-stable-code
    fn every_run_error_kind_has_a_distinct_facade_code_and_next_step() {
        let mut seen = std::collections::BTreeMap::new();
        for kind in E::ALL {
            let error = super::facade_error_for_kind(*kind);
            let code = error.code().to_owned();
            let diagnostic = error.diagnostic();
            assert_eq!(diagnostic.code, code, "{kind:?} lost its code at the edge");
            assert!(
                diagnostic.next.is_some(),
                "{kind:?} has no repair action at the edge"
            );
            if let Some(previous) = seen.insert(code.clone(), *kind) {
                panic!("{code} is shared by {previous:?} and {kind:?}");
            }
        }
        assert_eq!(seen.len(), E::ALL.len());
    }

    #[test]
    // Spec: docs/specs/cli.md#each-refusal-has-a-stable-code
    fn formerly_collapsed_kinds_have_typed_codes_and_actions() {
        for (kind, code, action) in [
            (E::Refused, "REFUSED", "named refusal cause"),
            (E::Unsupported, "UNSUPPORTED", "route and adapter"),
            (E::WriterScope, "WRITER_SCOPE", "managed worktree layout"),
            (E::Confinement, "CONFINEMENT", "confinement policy"),
            (E::DiskFloor, "DISK_FLOOR", "provenant gc --apply"),
            (E::MemoryPressure, "MEMORY_PRESSURE", "memory pressure"),
            (E::LaneCap, "LANE_CAP", "lane cap"),
            (E::BuildSettings, "BUILD_SETTINGS", "build settings"),
            (E::GuardianIdentity, "GUARDIAN_IDENTITY", "guardian process"),
            (
                E::WriterLeaseHeld,
                "writer_lease_held",
                "reconcile the holding attempt",
            ),
        ] {
            let error = super::facade_error_for_kind(kind);
            assert_eq!(error.code(), code, "{kind:?}");
            let diagnostic = error.diagnostic();
            assert!(
                diagnostic.next.unwrap().contains(action),
                "{kind:?} next step did not name {action}"
            );
        }
    }

    #[test]
    // Spec: docs/specs/run-launch.md#writer-binding
    fn writer_lease_holder_facts_reach_the_facade() {
        let holder = provenant_core::AttemptId::from_bytes([53; 16]);
        let error = super::run_error(provenant_run::RunError::Writer(
            provenant_confinement::worktrees::WorktreeError::WriterLeaseHeld {
                holder,
                branch: "refs/heads/holder-branch".into(),
                worktree: "/private/holder-worktree".into(),
                age: "4d 1h".into(),
                live: Some(false),
            },
        ));
        assert_eq!(error.code(), "writer_lease_held");
        // Holder metadata is available to peers alongside the typed code.
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["code"], "writer_lease_held");
        assert!(wire.to_string().contains("/private/holder-worktree"));
        let FacadeError::WriterLeaseHeld {
            holder: seen_holder,
            branch,
            worktree,
            age,
            live,
        } = error
        else {
            panic!("writer lease refusal lost its typed holder facts");
        };
        assert_eq!(seen_holder, Some(holder));
        assert_eq!(branch.as_deref(), Some("refs/heads/holder-branch"));
        assert_eq!(worktree.as_deref(), Some("/private/holder-worktree"));
        assert_eq!(age.as_deref(), Some("4d 1h"));
        assert_eq!(live, Some(false));
    }

    #[test]
    // Spec: docs/specs/cli.md#each-refusal-has-a-stable-code
    fn local_projection_detail_survives_a_kind_only_failure() {
        let projection = provenant_records::diagnostic::Diagnostic::new(E::WriterScope.code())
            .detail("candidate worktree path refused");
        let fail = provenant_cli::run::Fail::new(
            provenant_records::Outcome::Refused,
            E::WriterScope,
            "writer scope refused",
        );
        let fail = provenant_cli::run::Fail {
            projection: Some(Box::new(projection)),
            ..fail
        };
        let error = super::fail_error(fail);
        assert_eq!(error.code(), "WRITER_SCOPE");
        assert!(
            error
                .diagnostic()
                .detail
                .unwrap()
                .contains("candidate worktree path refused")
        );
    }

    #[test]
    fn fail_error_operation_io_names_the_operation_and_path() {
        let root = tempfile::tempdir().expect("create a temporary directory");
        let worktree = root.path().join("writer");
        let fail = provenant_cli::run::Fail::from(provenant_run::RunError::OperationIo {
            operation: "create worktree dir",
            path: Some(worktree.clone()),
            source: std::io::Error::other("resource temporarily unavailable"),
        });
        let error = super::fail_error(fail);
        let detail = error
            .diagnostic()
            .detail
            .expect("a run io failure keeps a local detail");
        let path_text = worktree.to_str().expect("test path is UTF-8");
        assert!(detail.contains("create worktree dir"), "{detail}");
        assert!(detail.contains(path_text), "{detail}");
        assert!(
            detail.contains("resource temporarily unavailable"),
            "{detail}"
        );
        let wire = serde_json::to_string(&error).expect("serialise facade error");
        assert!(!wire.contains(path_text), "{wire}");
        assert!(!wire.contains("resource temporarily unavailable"), "{wire}");
    }

    #[test]
    fn fail_error_filesystem_without_path_or_source_has_no_invented_detail() {
        let fail = provenant_cli::run::Fail::from(provenant_run::RunError::Filesystem(
            provenant_os::fs::FsError::NotPrivate {
                name: "payload".into(),
            },
        ));
        let error = super::fail_error(fail);
        assert_eq!(error.cause(), None);
        assert!(error.diagnostic().detail.is_none());
    }
}
