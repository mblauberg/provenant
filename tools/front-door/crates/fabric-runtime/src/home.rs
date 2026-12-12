//! One coordination home. Remote calls never mutate a local mirror.
use crate::{coordination::*, hosts::*};
use provenant_core::{ActorId, CancelToken, Clock, OperationId, ProjectId, StateRoot, WaitBudget};
use provenant_fabric_store::{PeerPhase, PeerPhaseChange, Request, Store};

pub enum CoordinationService<'a> {
    Local(Box<LocalCoordination<'a>>),
    Remote(Box<RemoteCoordination<'a>>),
}
pub struct RemoteCoordination<'a> {
    pub transport: Box<dyn PeerTransport + 'a>,
    pub peer: crate::config::Peer,
    pub request: PeerRequest,
    pub journal: Store,
    pub project: ProjectId,
    pub actor: ActorId,
    pub clock: &'a dyn Clock,
}
impl<'a> CoordinationService<'a> {
    pub fn open(
        root: &StateRoot,
        project: ProjectId,
        actor: ActorId,
        observation: ObservationSettings,
        clock: &'a dyn Clock,
        backoff: &'a dyn Pause,
        cancel: &CancelToken,
    ) -> Result<Self, CoordinationError> {
        Ok(Self::Local(Box::new(LocalCoordination::open(
            root,
            project,
            actor,
            observation,
            clock,
            backoff,
            cancel,
        )?)))
    }
    pub fn new(
        store: Store,
        project: ProjectId,
        actor: ActorId,
        observation: ObservationSettings,
        clock: &'a dyn Clock,
        backoff: &'a dyn Pause,
    ) -> Self {
        Self::Local(Box::new(LocalCoordination::new(
            store,
            project,
            actor,
            observation,
            clock,
            backoff,
        )))
    }

    pub fn mutate(
        &self,
        input: Mutation,
        id: &OperationId,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<MutationResult, CoordinationError> {
        match self {
            Self::Local(service) => service.mutate(input, id, budget, cancel),
            Self::Remote(remote) => {
                let input = match input {
                    Mutation::Mail(v) => CoordinationInput::Mail {
                        input: v,
                        extra: Default::default(),
                    },
                    Mutation::Events(v) => CoordinationInput::Events {
                        input: v,
                        extra: Default::default(),
                    },
                    Mutation::Claim(v) => CoordinationInput::Claim {
                        input: v,
                        extra: Default::default(),
                    },
                };
                Ok(
                    match remote.call(input, Some(id.clone()), budget, cancel)? {
                        CoordinationResult::Mail { result: v, .. } => MutationResult::Mail(v),
                        CoordinationResult::Events { result: v, .. } => MutationResult::Events(v),
                        CoordinationResult::Claim { result: v, .. } => MutationResult::Claim(v),
                    },
                )
            }
        }
    }
}
impl RemoteCoordination<'_> {
    fn call(
        &self,
        input: CoordinationInput,
        id: Option<OperationId>,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<CoordinationResult, CoordinationError> {
        let operation_id = if input.mutation().is_some() {
            Some(match id {
                Some(id) => id,
                None => OperationId::parse(&provenant_core::hex(
                    &provenant_os::fs::entropy_128().map_err(CoordinationError::Entropy)?,
                ))
                .map_err(|_| CoordinationError::EntropyEncoding)?,
            })
        } else {
            None
        };
        let mut request = self.request.clone();
        request.action = PeerAction::Coordination {
            extra: Default::default(),
            input,
            operation_id,
        };
        let store_request = Request {
            clock: self.clock,
            cancel,
        };
        let response = if let Some(id) = request.operation() {
            let bytes =
                serde_json::to_vec(&request).map_err(CoordinationError::ResponseEncoding)?;
            let operation = self.journal.prepare_peer(
                self.project,
                self.actor,
                &id,
                request.digest()?,
                &bytes,
                &store_request,
            )?;
            match operation.phase {
                PeerPhase::Committed => decode_recorded_response(
                    operation.response.as_deref().ok_or(PeerError::Frame)?,
                )?,
                PeerPhase::Sent | PeerPhase::Unknown => {
                    // Recover the owning home's receipt; never resend mutation.
                    let mut recovery = request.clone();
                    recovery.action = PeerAction::Receipt {
                        extra: Default::default(),
                        graph_context: None,
                        operation_id: id.clone(),
                    };
                    let response = self
                        .transport
                        .exchange(&self.peer, &recovery, budget, cancel)
                        .map_err(|error| match error {
                            PeerError::ProtocolMismatch { .. } => error,
                            PeerError::Refused { error: ref refusal }
                                if refusal.code() == PEER_UPGRADE_PENDING =>
                            {
                                error
                            }
                            _ => PeerError::Unknown {
                                operation_id: id.clone(),
                            },
                        })?;
                    if !matches!(response.result, PeerResult::Coordination { .. }) {
                        return Err(PeerError::Unknown { operation_id: id }.into());
                    }
                    self.journal.peer_phase(
                        self.project,
                        self.actor,
                        &id,
                        PeerPhaseChange::Committed {
                            response: serde_json::to_vec(&response)
                                .map_err(CoordinationError::ResponseEncoding)?,
                        },
                        &store_request,
                    )?;
                    response
                }
                PeerPhase::Prepared => {
                    self.journal.peer_phase(
                        self.project,
                        self.actor,
                        &id,
                        PeerPhaseChange::Sent,
                        &store_request,
                    )?;
                    match self
                        .transport
                        .exchange(&self.peer, &request, budget, cancel)
                    {
                        Ok(response) => {
                            if let PeerResult::Error {
                                data:
                                    crate::hosts::PeerResultError {
                                        error:
                                            facade::FacadeError::LaunchUnknown {
                                                operation_id: response_id,
                                                ..
                                            },
                                        ..
                                    },
                                ..
                            } = &response.result
                                && response_id != &id
                            {
                                self.journal.peer_phase(
                                    self.project,
                                    self.actor,
                                    &id,
                                    PeerPhaseChange::Unknown,
                                    &store_request,
                                )?;
                                return Err(PeerError::Frame.into());
                            }
                            let commit = match &response.result {
                                PeerResult::Coordination { .. } => true,
                                PeerResult::Error {
                                    data: crate::hosts::PeerResultError { error, .. },
                                    ..
                                } if is_retryable_refusal(error) => {
                                    // Resending is safe here: the owner records a receipt per
                                    // operation id, so a late-applied mutation replays, not repeats.
                                    self.journal
                                        .retry_peer(self.project, self.actor, &id, &store_request)
                                        .map_err(|_| PeerError::Unknown {
                                            operation_id: id.clone(),
                                        })?;
                                    false
                                }
                                PeerResult::Error {
                                    data: crate::hosts::PeerResultError { error, .. },
                                    ..
                                } if is_definitive_refusal(error) => true,
                                _ => {
                                    let _ = self.journal.peer_phase(
                                        self.project,
                                        self.actor,
                                        &id,
                                        PeerPhaseChange::Unknown,
                                        &store_request,
                                    );
                                    return Err(PeerError::Unknown { operation_id: id }.into());
                                }
                            };
                            if commit {
                                self.journal
                                    .peer_phase(
                                        self.project,
                                        self.actor,
                                        &id,
                                        PeerPhaseChange::Committed {
                                            response: serde_json::to_vec(&response)
                                                .map_err(CoordinationError::ResponseEncoding)?,
                                        },
                                        &store_request,
                                    )
                                    .map_err(|_| PeerError::Unknown {
                                        operation_id: id.clone(),
                                    })?;
                            }
                            response
                        }
                        Err(error @ PeerError::ProtocolMismatch { .. }) => {
                            self.journal.retry_peer(
                                self.project,
                                self.actor,
                                &id,
                                &store_request,
                            )?;
                            return Err(error.into());
                        }
                        Err(error @ PeerError::Refused { .. })
                            if error.code() == PEER_UPGRADE_PENDING =>
                        {
                            self.journal.retry_peer(
                                self.project,
                                self.actor,
                                &id,
                                &store_request,
                            )?;
                            return Err(error.into());
                        }
                        Err(_) => {
                            // Sent already recovers from the owner's receipt if this write fails.
                            let _ = self.journal.peer_phase(
                                self.project,
                                self.actor,
                                &id,
                                PeerPhaseChange::Unknown,
                                &store_request,
                            );
                            return Err(PeerError::Unknown { operation_id: id }.into());
                        }
                    }
                }
            }
        } else {
            self.transport
                .exchange(&self.peer, &request, budget, cancel)?
        };
        match response.result {
            PeerResult::Coordination { data: value, .. } => Ok(value),
            PeerResult::Error {
                data:
                    crate::hosts::PeerResultError {
                        error: facade::FacadeError::LaunchUnknown { .. },
                        ..
                    },
                ..
            } => {
                // Uncertain mutations returned above with their locally frozen
                // ID. A read cannot have an uncertain launch.
                Err(PeerError::Frame.into())
            }
            PeerResult::Error {
                data: crate::hosts::PeerResultError { error, .. },
                ..
            } => Err(PeerError::Refused { error }.into()),
            _ => Err(PeerError::Frame.into()),
        }
    }
}

fn is_retryable_refusal(error: &facade::FacadeError) -> bool {
    use provenant_core::retry::{RetryCause, is_transient};
    is_transient(match error {
        facade::FacadeError::Busy => RetryCause::Contention,
        facade::FacadeError::Timeout => RetryCause::Timeout,
        facade::FacadeError::Cancelled => RetryCause::Cancelled,
        // A spent forge allowance clears with time, like contention; its typed
        // refusal must be retried instead of treated as a permanent verdict.
        facade::FacadeError::RunKind { run_code, .. }
            if run_code == "FORGE_QUOTA_EXHAUSTED" || run_code == PEER_UPGRADE_PENDING =>
        {
            RetryCause::Contention
        }
        _ => RetryCause::Permanent,
    })
}

fn is_definitive_refusal(error: &facade::FacadeError) -> bool {
    use facade::FacadeError;
    matches!(
        error,
        FacadeError::InvalidInput { .. }
            | FacadeError::NotFound
            | FacadeError::Conflict
            | FacadeError::GenerationConflict { .. }
            | FacadeError::NotTerminal
            | FacadeError::OperationConflict
            | FacadeError::StaleFence
            | FacadeError::PeerVersion
            | FacadeError::PeerProtocolMismatch { .. }
            | FacadeError::UpgradeRefused
            | FacadeError::UpgradeRequired { .. }
            | FacadeError::HomeUnavailable
    )
}

macro_rules! route {
    ($method:ident,$input:ty,$result:ty,$variant:ident) => {
        fn $method(
            &self,
            input: $input,
            budget: WaitBudget,
            cancel: &CancelToken,
        ) -> Result<$result, CoordinationError> {
            if (CoordinationInput::$variant {
                input: input.clone(),
                extra: Default::default(),
            })
            .mutation()
            .is_some()
            {
                return Err(CoordinationError::InvalidInput(
                    "mutation requires an operation id",
                ));
            }
            match self {
                Self::Local(service) => service.$method(input, budget, cancel),
                Self::Remote(remote) => {
                    match remote.call(
                        CoordinationInput::$variant {
                            input,
                            extra: Default::default(),
                        },
                        None,
                        budget,
                        cancel,
                    )? {
                        CoordinationResult::$variant { result: value, .. } => Ok(value),
                        _ => Err(PeerError::Frame.into()),
                    }
                }
            }
        }
    };
}
impl CoordinationApi for CoordinationService<'_> {
    fn mutate(
        &self,
        input: Mutation,
        operation_id: Option<OperationId>,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<MutationResult, CoordinationError> {
        let operation_id = match operation_id {
            Some(operation_id) => operation_id,
            None => OperationId::parse(&provenant_core::hex(
                &provenant_os::fs::entropy_128().map_err(CoordinationError::Entropy)?,
            ))
            .map_err(|_| CoordinationError::EntropyEncoding)?,
        };
        CoordinationService::mutate(self, input, &operation_id, budget, cancel)
    }

    route!(mail, MailInput, MailResult, Mail);
    route!(events, EventsInput, EventsResult, Events);
    route!(claim, ClaimInput, ClaimResult, Claim);
}

impl<'a> CoordinationService<'a> {
    /// Composition supplies the already resolved identity and OS owners. A
    /// configured remote home is the only write target, with no local fallback.
    #[allow(clippy::too_many_arguments)]
    pub fn for_identity(
        root: &StateRoot,
        identity: &crate::identity::Identity,
        config: &crate::config::FabricConfig,
        observation: ObservationSettings,
        home: &'a std::path::Path,
        cwd: &'a std::path::Path,
        executor: &'a dyn provenant_os::exec::Executor,
        clock: &'a dyn Clock,
        backoff: &'a dyn Pause,
        cancel: &CancelToken,
    ) -> Result<Self, CoordinationError> {
        if let Some(project) = &identity.federation
            && let Some(host) = config
                .home_hosts
                .get(project.key.as_str())
                .filter(|h| **h != identity.host)
        {
            let peer = config
                .peers
                .values()
                .find(|p| p.host == *host)
                .cloned()
                .ok_or(PeerError::Unavailable)?;
            let request = PeerRequest::new(
                *host,
                identity.host,
                identity.inbox.agent.clone(),
                ProjectLocator::new(identity, home)?,
                PeerAction::Health {
                    extra: Default::default(),
                },
            );
            let executable = discover_ssh_executable(config.ssh_executable.as_deref())?;
            let transport = SshTransport {
                executor,
                clock,
                home,
                cwd,
                executable,
                seconds: config.limits.peer_seconds,
                probes: None,
            };
            let store_request = Request { clock, cancel };
            let journal = Store::open(root, &store_request)?;
            return Ok(Self::Remote(Box::new(RemoteCoordination {
                transport: Box::new(transport),
                peer,
                request,
                journal,
                project: identity.project,
                actor: identity.inbox.actor,
                clock,
            })));
        }
        Self::open(
            root,
            identity.project,
            identity.inbox.actor,
            observation,
            clock,
            backoff,
            cancel,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::RemoteCoordination;
    use crate::coordination::facade;
    use crate::{
        coordination::{CoordinationError, EventsInput, EventsResult},
        hosts::{
            CoordinationInput, CoordinationResult, PEER_UPGRADE_PENDING, PROTOCOL, PeerAction,
            PeerError, PeerRequest, PeerResponse, PeerResult, PeerTransport, ProjectLocator,
        },
        identity::CrossHostProjectKey,
    };
    use provenant_core::{
        ActorId, CancelToken, Clock, HostId, OperationId, ProjectId, RootInputs, StateRoot,
        WaitBudget,
    };
    use provenant_fabric_store::{PeerPhase, PeerPhaseChange, Request, Store};
    use provenant_os::{clock::SystemClock, fs::SystemPathResolver};
    use std::{
        os::unix::fs::PermissionsExt,
        path::Path,
        sync::{Arc, Mutex},
    };

    #[derive(Default)]
    struct ReceiptPeer {
        actions: Arc<Mutex<Vec<PeerAction>>>,
    }
    impl PeerTransport for ReceiptPeer {
        fn exchange(
            &self,
            _peer: &crate::config::Peer,
            request: &PeerRequest,
            _budget: WaitBudget,
            _cancel: &CancelToken,
        ) -> std::result::Result<PeerResponse, PeerError> {
            let mut actions = self.actions.lock().unwrap();
            let first = actions.is_empty();
            actions.push(request.action.clone());
            if first {
                assert!(matches!(
                    &request.action,
                    PeerAction::Coordination {
                        input: CoordinationInput::Events {
                            input: EventsInput::Note { .. },
                            extra: _
                        },
                        operation_id: Some(_),
                        ..
                    }
                ));
                // The owner may have committed the mutation, but this caller
                // receives no reply and must recover only via Receipt.
                return Err(PeerError::Unavailable);
            }
            assert!(matches!(&request.action, PeerAction::Receipt { .. }));
            Ok(PeerResponse {
                extra: Default::default(),
                version: request.version,
                protocol: PROTOCOL,
                host: request.target_host,
                project: request.project.key.clone(),
                result: PeerResult::Coordination {
                    data: CoordinationResult::Events {
                        result: EventsResult::Noted {
                            extra: Default::default(),
                            seq: 73,
                        },
                        extra: Default::default(),
                    },
                    extra: Default::default(),
                },
            })
        }
    }

    struct TransientThenSuccessPeer {
        actions: Arc<Mutex<Vec<PeerAction>>>,
        error: facade::FacadeError,
    }
    impl PeerTransport for TransientThenSuccessPeer {
        fn exchange(
            &self,
            _peer: &crate::config::Peer,
            request: &PeerRequest,
            _budget: WaitBudget,
            _cancel: &CancelToken,
        ) -> std::result::Result<PeerResponse, PeerError> {
            let mut actions = self.actions.lock().unwrap();
            let first = actions.is_empty();
            actions.push(request.action.clone());
            if first {
                assert!(matches!(
                    &request.action,
                    PeerAction::Coordination {
                        input: CoordinationInput::Events {
                            input: EventsInput::Note { .. },
                            extra: _
                        },
                        operation_id: Some(_),
                        ..
                    }
                ));
                return Ok(PeerResponse {
                    extra: Default::default(),
                    version: request.version,
                    protocol: PROTOCOL,
                    host: request.target_host,
                    project: request.project.key.clone(),
                    result: PeerResult::Error {
                        data: crate::hosts::PeerResultError {
                            extra: Default::default(),
                            error: self.error.clone(),
                        },
                        extra: Default::default(),
                    },
                });
            }

            assert!(matches!(
                &request.action,
                PeerAction::Coordination {
                    input: CoordinationInput::Events {
                        input: EventsInput::Note { .. },
                        extra: _
                    },
                    operation_id: Some(_),
                    ..
                }
            ));
            Ok(PeerResponse {
                extra: Default::default(),
                version: request.version,
                protocol: PROTOCOL,
                host: request.target_host,
                project: request.project.key.clone(),
                result: PeerResult::Coordination {
                    data: CoordinationResult::Events {
                        result: EventsResult::Noted {
                            extra: Default::default(),
                            seq: 73,
                        },
                        extra: Default::default(),
                    },
                    extra: Default::default(),
                },
            })
        }
    }

    struct RemoteFixture {
        _temporary: tempfile::TempDir,
        root: StateRoot,
        clock: SystemClock,
        cancel: CancelToken,
        budget: WaitBudget,
        local_host: HostId,
        remote_host: HostId,
        project: ProjectId,
        actor: ActorId,
        project_key: CrossHostProjectKey,
    }
    impl RemoteFixture {
        fn new() -> Self {
            let temporary = crate::test_support::tempdir().unwrap();
            std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let base = temporary.path().canonicalize().unwrap();
            let mut inputs = RootInputs::new(base.join("home"), base.join("checkout"));
            inputs.state_dir = Some(base.join("state"));
            let root: StateRoot = inputs.resolve(&SystemPathResolver).unwrap().state;
            let clock = SystemClock::new();
            let cancel = CancelToken::new();
            let budget = WaitBudget::cli(clock.mono_now(), 30).unwrap();
            let local_host = HostId::from_bytes([81; 16]);
            let remote_host = HostId::from_bytes([82; 16]);
            let project_key = CrossHostProjectKey::from_home(
                Path::new("/home/local"),
                Path::new("/home/local/project/.git"),
            )
            .unwrap();
            Self {
                _temporary: temporary,
                root,
                clock,
                cancel,
                budget,
                local_host,
                remote_host,
                project: ProjectId::from_bytes([83; 16]),
                actor: ActorId::from_bytes([84; 16]),
                project_key,
            }
        }

        fn remote<'a>(&'a self, transport: Box<dyn PeerTransport + 'a>) -> RemoteCoordination<'a> {
            let request = PeerRequest {
                extra: Default::default(),
                release: None,
                release_probe: false,
                version: 1,
                protocol: PROTOCOL,
                target_host: self.remote_host,
                source_host: self.local_host,
                trace: Default::default(),
                agent: "chair".into(),
                project: ProjectLocator {
                    extra: Default::default(),
                    key: self.project_key.clone(),
                    common_dir: "project/.git".into(),
                },
                action: PeerAction::Health {
                    extra: Default::default(),
                },
            };
            let store_request = Request {
                clock: &self.clock,
                cancel: &self.cancel,
            };
            let journal = Store::open(&self.root, &store_request).unwrap();
            RemoteCoordination {
                transport,
                peer: crate::config::Peer {
                    host: self.remote_host,
                    destination: "worker".into(),
                    remote_executable: None,
                    connect_timeout_seconds: 10,
                },
                request,
                journal,
                project: self.project,
                actor: self.actor,
                clock: &self.clock,
            }
        }
    }

    fn note(text: &str) -> CoordinationInput {
        CoordinationInput::Events {
            input: EventsInput::Note {
                extra: Default::default(),
                note: text.to_owned(),
                dedup_key: Some("handoff-note-1".into()),
            },
            extra: Default::default(),
        }
    }

    fn noted(result: CoordinationResult) -> i64 {
        match result {
            CoordinationResult::Events {
                result: EventsResult::Noted { seq, .. },
                ..
            } => seq,
            _ => panic!("expected a noted event receipt"),
        }
    }

    #[test]
    fn remote_coordination_preserves_protocol_mismatch_on_mutation_and_recovery() {
        struct WrongProtocol;
        impl PeerTransport for WrongProtocol {
            fn exchange(
                &self,
                peer: &crate::config::Peer,
                _: &PeerRequest,
                _: WaitBudget,
                _: &CancelToken,
            ) -> Result<PeerResponse, PeerError> {
                Err(PeerError::ProtocolMismatch {
                    peer: peer.destination.clone(),
                    remote: 1,
                    expected: crate::hosts::PROTOCOL,
                })
            }
        }
        let fixture = RemoteFixture::new();
        let remote = fixture.remote(Box::new(WrongProtocol));
        let id = OperationId::parse("wrong-protocol").unwrap();
        for recovery in [false, false, true] {
            if recovery {
                remote
                    .journal
                    .peer_phase(
                        fixture.project,
                        fixture.actor,
                        &id,
                        PeerPhaseChange::Sent,
                        &Request {
                            clock: &fixture.clock,
                            cancel: &fixture.cancel,
                        },
                    )
                    .unwrap();
            }
            let error = remote
                .call(
                    note("hello"),
                    Some(id.clone()),
                    fixture.budget,
                    &fixture.cancel,
                )
                .unwrap_err();
            assert_eq!(error.code(), "peer_version");
            assert_eq!(
                error.to_string(),
                format!(
                    "peer worker speaks protocol 1, this host expects protocol {PROTOCOL}; upgrade both"
                )
            );
            let operation = remote
                .journal
                .lookup_peer(
                    fixture.project,
                    fixture.actor,
                    &id,
                    &Request {
                        clock: &fixture.clock,
                        cancel: &fixture.cancel,
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                operation.phase,
                if recovery {
                    PeerPhase::Sent
                } else {
                    PeerPhase::Prepared
                }
            );
        }
    }

    #[test]
    fn remote_coordination_read_rejects_forged_operation_errors() {
        struct ErrorPeer {
            error: facade::FacadeError,
        }
        impl PeerTransport for ErrorPeer {
            fn exchange(
                &self,
                _peer: &crate::config::Peer,
                request: &PeerRequest,
                _budget: WaitBudget,
                _cancel: &CancelToken,
            ) -> Result<PeerResponse, PeerError> {
                assert!(request.operation().is_none());
                Ok(PeerResponse {
                    extra: Default::default(),
                    version: request.version,
                    protocol: PROTOCOL,
                    host: request.target_host,
                    project: request.project.key.clone(),
                    result: PeerResult::Error {
                        data: crate::hosts::PeerResultError {
                            extra: Default::default(),
                            error: self.error.clone(),
                        },
                        extra: Default::default(),
                    },
                })
            }
        }
        let launch_unknown = facade::FacadeError::LaunchUnknown {
            detail: None,
            operation_id: OperationId::parse("forged").unwrap(),
        };
        for (error, corrupt) in [(launch_unknown, true), (facade::FacadeError::Busy, false)] {
            let fixture = RemoteFixture::new();
            let remote = fixture.remote(Box::new(ErrorPeer { error }));
            let error = remote
                .call(
                    CoordinationInput::Events {
                        input: EventsInput::Read {
                            extra: Default::default(),
                            after: None,
                            limit: 1,
                            wait_seconds: None,
                        },
                        extra: Default::default(),
                    },
                    None,
                    fixture.budget,
                    &fixture.cancel,
                )
                .unwrap_err();
            if corrupt {
                assert!(matches!(error, CoordinationError::Peer(PeerError::Frame)));
                assert_eq!(error.code(), "state_corrupt");
            } else {
                assert!(matches!(
                    error,
                    CoordinationError::Peer(PeerError::Refused { .. })
                ));
                assert_eq!(error.code(), "busy");
            }
        }
    }

    #[test]
    fn remote_coordination_forged_refusal_stays_unknown() {
        struct ForgedPeer(facade::FacadeError);
        impl PeerTransport for ForgedPeer {
            fn exchange(
                &self,
                _peer: &crate::config::Peer,
                request: &PeerRequest,
                _budget: WaitBudget,
                _cancel: &CancelToken,
            ) -> Result<PeerResponse, PeerError> {
                Ok(PeerResponse {
                    extra: Default::default(),
                    version: request.version,
                    protocol: PROTOCOL,
                    host: request.target_host,
                    project: request.project.key.clone(),
                    result: PeerResult::Error {
                        data: crate::hosts::PeerResultError {
                            extra: Default::default(),
                            error: self.0.clone(),
                        },
                        extra: Default::default(),
                    },
                })
            }
        }
        let error = facade::FacadeError::LaunchUnknown {
            detail: None,
            operation_id: OperationId::parse("forged").unwrap(),
        };
        let fixture = RemoteFixture::new();
        let remote = fixture.remote(Box::new(ForgedPeer(error)));
        let operation = OperationId::parse("real-operation").unwrap();
        let error = remote
            .call(
                note("forged refusal"),
                Some(operation.clone()),
                fixture.budget,
                &fixture.cancel,
            )
            .unwrap_err();
        assert!(matches!(error, CoordinationError::Peer(PeerError::Frame)));
        assert_eq!(error.code(), "state_corrupt");
        let request = Request {
            clock: &fixture.clock,
            cancel: &fixture.cancel,
        };
        let pending = remote
            .journal
            .lookup_peer(fixture.project, fixture.actor, &operation, &request)
            .unwrap()
            .unwrap();
        assert_eq!(pending.phase, PeerPhase::Unknown);
        assert!(pending.response.is_none());
    }

    #[test]
    fn remote_coordination_recovers_lost_reply_by_receipt_then_replays_locally() {
        let fixture = RemoteFixture::new();
        let operation = OperationId::parse("coordination-lost-reply-1").unwrap();
        let peer_actions = Arc::new(Mutex::new(Vec::new()));
        let remote = fixture.remote(Box::new(ReceiptPeer {
            actions: Arc::clone(&peer_actions),
        }));

        assert!(matches!(
            remote.call(
                note("first body"),
                Some(operation.clone()),
                fixture.budget,
                &fixture.cancel,
            ),
            Err(CoordinationError::Peer(PeerError::Unknown { operation_id }))
                if operation_id == operation
        ));
        let actions_after_loss = peer_actions.lock().unwrap().clone();
        assert_eq!(actions_after_loss.len(), 1);
        assert!(matches!(
            &actions_after_loss[0],
            PeerAction::Coordination { operation_id: Some(id), .. } if id == &operation
        ));
        let journal_request = Request {
            clock: &fixture.clock,
            cancel: &fixture.cancel,
        };
        let pending = remote
            .journal
            .lookup_peer(fixture.project, fixture.actor, &operation, &journal_request)
            .unwrap()
            .unwrap();
        assert_eq!(pending.phase, PeerPhase::Unknown);

        assert_eq!(
            noted(
                remote
                    .call(
                        note("first body"),
                        Some(operation.clone()),
                        fixture.budget,
                        &fixture.cancel,
                    )
                    .unwrap()
            ),
            73
        );
        let actions_after_receipt = peer_actions.lock().unwrap().clone();
        assert_eq!(actions_after_receipt.len(), 2);
        assert!(matches!(
            &actions_after_receipt[1],
            PeerAction::Receipt { operation_id, .. } if operation_id == &operation
        ));
        let committed = remote
            .journal
            .lookup_peer(fixture.project, fixture.actor, &operation, &journal_request)
            .unwrap()
            .unwrap();
        assert_eq!(committed.phase, PeerPhase::Committed);

        // A committed same-body replay is answered from the journal.
        assert_eq!(
            noted(
                remote
                    .call(
                        note("first body"),
                        Some(operation.clone()),
                        fixture.budget,
                        &fixture.cancel,
                    )
                    .unwrap()
            ),
            73
        );
        assert_eq!(peer_actions.lock().unwrap().len(), 2);

        // Same key with a changed mutation conflicts before contacting the peer.
        assert!(matches!(
            remote.call(
                note("changed body"),
                Some(operation),
                fixture.budget,
                &fixture.cancel,
            ),
            Err(CoordinationError::Store(
                provenant_fabric_store::Error::Conflict
            ))
        ));
        assert_eq!(peer_actions.lock().unwrap().len(), 2);
    }

    #[test]
    fn remote_coordination_transient_error_remains_retryable() {
        for error in [
            facade::FacadeError::Busy,
            facade::FacadeError::Timeout,
            facade::FacadeError::Cancelled,
            facade::FacadeError::RunKind {
                run_code: PEER_UPGRADE_PENDING.into(),
                next: "wait 5 seconds and retry".into(),
                detail: None,
                resource: None,
            },
        ] {
            let fixture = RemoteFixture::new();
            let actions = Arc::new(Mutex::new(Vec::new()));
            let remote = fixture.remote(Box::new(TransientThenSuccessPeer {
                actions: Arc::clone(&actions),
                error: error.clone(),
            }));
            let operation = OperationId::parse("transient-peer-operation-1").unwrap();

            assert!(matches!(
                remote.call(
                    note("retry transient operation"),
                    Some(operation.clone()),
                    fixture.budget,
                    &fixture.cancel,
                ),
                Err(CoordinationError::Peer(PeerError::Refused { error: actual }))
                    if actual == error
            ));
            assert_eq!(
                noted(
                    remote
                        .call(
                            note("retry transient operation"),
                            Some(operation.clone()),
                            fixture.budget,
                            &fixture.cancel,
                        )
                        .unwrap()
                ),
                73
            );
            assert_eq!(actions.lock().unwrap().len(), 2);
            assert!(matches!(
                &actions.lock().unwrap()[0],
                PeerAction::Coordination { operation_id: Some(id), .. } if id == &operation
            ));
            assert!(matches!(
                &actions.lock().unwrap()[1],
                PeerAction::Coordination { operation_id: Some(id), .. } if id == &operation
            ));
        }
    }

    /// Issue #3986: a spent forge allowance is a wait, not a permanent verdict,
    /// so a peer refusing with FORGE_QUOTA_EXHAUSTED is resent like other
    /// transient causes. One quota code exists: the observer's transient.
    #[test]
    fn forge_quota_refusal_is_retryable() {
        let quota = facade::FacadeError::RunKind {
            run_code: "FORGE_QUOTA_EXHAUSTED".into(),
            next: "retry after 2026-11-26T12:00:00Z".into(),
            detail: None,
            resource: None,
        };
        assert!(super::is_retryable_refusal(&quota));
        let permanent = facade::FacadeError::RunKind {
            run_code: "DISK_FLOOR".into(),
            next: "run provenant gc --apply".into(),
            detail: None,
            resource: None,
        };
        assert!(!super::is_retryable_refusal(&permanent));
    }
}
