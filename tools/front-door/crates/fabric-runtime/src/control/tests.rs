use super::*;
use crate::coordination::{CoordinationApi, LocalCoordination, MailInput, MailResult};
use provenant_core::{
    HostId, MonoTime, PathResolver, ProjectId, RootInputs, TestClock, ThreadPause, WaitBudget,
    WallTime,
};
use std::{
    io,
    path::{Path, PathBuf},
};

struct Resolver;
impl PathResolver for Resolver {
    fn resolve_existing_ancestor(&self, path: &Path) -> io::Result<PathBuf> {
        if path.exists() {
            path.canonicalize()
        } else {
            Ok(self
                .resolve_existing_ancestor(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?
                .join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?))
        }
    }
}
struct Fixture {
    _temp: tempfile::TempDir,
    root: StateRoot,
    identity: Identity,
    clock: TestClock,
    cancel: CancelToken,
}
impl Fixture {
    fn new() -> Self {
        let temp = crate::test_support::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let mut roots = RootInputs::new(base.join("home"), base.join("repo"));
        roots.state_dir = Some(base.join("state"));
        let host = HostId::from_bytes([1; 16]);
        let identity = Identity {
            project: ProjectId::from_bytes([2; 16]),
            host,
            inbox: crate::identity::Address::new(host, "chair").unwrap(),
            client: "test".into(),
            cwd: provenant_records::AbsolutePath::new(&base).unwrap(),
            common_dir: provenant_records::AbsolutePath::new(&base).unwrap(),
            federation: None,
        };
        Self {
            _temp: temp,
            root: roots.resolve(&Resolver).unwrap().state,
            identity,
            clock: TestClock::new(
                WallTime::from_micros(2_000_000_000_000_000).unwrap(),
                MonoTime::from_micros(0),
            ),
            cancel: CancelToken::new(),
        }
    }
    fn service(&self) -> ControlService<'_> {
        ControlService::open(&self.root, &self.identity, &self.clock, &self.cancel).unwrap()
    }
    fn call(&self, input: ControlInput) -> Result<ControlResult, ControlError> {
        self.service().execute(input, &self.cancel)
    }
}
fn config() -> crate::config::FabricConfig {
    serde_json::from_value(serde_json::json!({"agent_label":"chair","client_label":"test","home_hosts":{},"peers":{},"limits":{"body_bytes":65536,"input_frame_bytes":1048576,"json_depth":64,"page_rows":100,"output_lines":500,"output_bytes":65536,"result_bytes":1048576,"peer_seconds":30,"graph_timeout_seconds":14400}})).unwrap()
}
fn op(text: &str) -> Option<OperationId> {
    Some(OperationId::parse(text).unwrap())
}

#[test]
fn graph_steer_context_round_trips_and_rejects_malformed_values() {
    let context = super::GraphSteerContext {
        launch_actor: ActorId::from_bytes([4; 16]),
        launch_operation: OperationId::parse("graph-steer-op").unwrap(),
        origin_work_key: provenant_records::WorkKey::new(
            provenant_core::ProjectId::from_bytes([5; 16]),
            "g-steer",
            "node",
            1,
        )
        .unwrap(),
    };
    let encoded = serde_json::to_value(&context).unwrap();
    assert_eq!(
        serde_json::from_value::<super::GraphSteerContext>(encoded.clone()).unwrap(),
        context
    );
    for field in ["launch_actor", "launch_operation", "origin_work_key"] {
        let mut malformed = encoded.clone();
        malformed[field] = serde_json::json!(false);
        assert!(serde_json::from_value::<super::GraphSteerContext>(malformed).is_err());
    }
}

fn chair_message(session: &str, text: &str, id: &str) -> ControlInput {
    ControlInput::ChairMessage {
        extra: Default::default(),
        session: session.into(),
        text: text.into(),
        channel: InteractionChannel::Console,
        operation_id: op(id),
    }
}
fn steer(text: &str, id: &str) -> ControlInput {
    steer_with(text, id, false)
}
fn steer_with(text: &str, id: &str, now: bool) -> ControlInput {
    ControlInput::Steer {
        extra: Default::default(),
        graph_context: None,
        attempt: provenant_core::AttemptId::from_bytes([7; 16]),
        text: text.into(),
        operation_id: op(id),
        now,
    }
}
fn control_route(provider: Option<Harness>, launch: LaunchKind) -> ControlRoute {
    ControlRoute {
        provider,
        launch,
        registered: launch == LaunchKind::Chair,
        target: "target".into(),
    }
}
fn control(
    f: &Fixture,
    route: ControlRoute,
    input: ControlInput,
) -> Result<ControlReceipt, ControlError> {
    let lookup = move |_: &ControlInput, _: &Request<'_>| Ok(route.clone());
    Ok(f.service()
        .with_control_lookup(&lookup)
        .execute(input, &f.cancel)?
        .into_receipt())
}
fn mailbox(f: &Fixture, recipient: ActorId) -> Vec<provenant_fabric_store::Delivery> {
    let request = Request {
        clock: &f.clock,
        cancel: &f.cancel,
    };
    Store::open(&f.root, &request)
        .unwrap()
        .read_mail(f.identity.project, recipient, Some(0), 50, &request)
        .unwrap()
        .items
}

#[test]
fn chair_message_queues_mail_replays_and_refuses_a_conflicting_reuse() {
    let f = Fixture::new();
    let route = || control_route(None, LaunchKind::Chair);
    let first = control(
        &f,
        route(),
        chair_message("session-a", "look at CI", "msg-1"),
    )
    .unwrap();
    assert_eq!(first.state, ControlState::Queued);
    assert_eq!(first.transport, Some(ControlTransport::FabricMail));
    assert_eq!(first.control, ControlKind::ChairMessage);
    let replay = control(
        &f,
        route(),
        chair_message("session-a", "look at CI", "msg-1"),
    )
    .unwrap();
    assert_eq!(replay, first);
    let conflict = control(
        &f,
        route(),
        chair_message("session-a", "different", "msg-1"),
    );
    assert!(matches!(
        conflict,
        Err(ControlError::Mutation { ref source, .. }) if source.code() == "operation_conflict"
    ));
    let mail = mailbox(&f, chair_session_mailbox(f.identity.project, "session-a"));
    assert_eq!(mail.len(), 1);
    assert!(mail[0].message.body.contains("look at CI"));
    assert!(mail[0].message.body.contains("not an approval"));
}

#[test]
fn steer_receipt_names_continuation_and_replay_does_not_redeliver() {
    let f = Fixture::new();
    let route = control_route(Some(Harness::Codex), LaunchKind::Lane);
    let lookup = move |_: &ControlInput, _: &Request<'_>| Ok(route.clone());
    let deliveries = std::cell::Cell::new(0);
    let delivery = |attempt, operation: &OperationId, text: &str, now: bool, _: &Request<'_>| {
        assert_eq!(attempt, provenant_core::AttemptId::from_bytes([7; 16]));
        assert_eq!(operation.as_str(), "steer-receipt");
        assert_eq!(text, "Inspect the failing path.");
        assert!(!now);
        deliveries.set(deliveries.get() + 1);
        Ok(MessageId::from_bytes([8; 16]))
    };
    let execute = |text| {
        f.service()
            .with_control_lookup(&lookup)
            .with_steer_delivery(&delivery)
            .execute(steer(text, "steer-receipt"), &f.cancel)
    };

    let first = execute("Inspect the failing path.").unwrap().into_receipt();
    assert_eq!(first.support, ControlSupport::ContinuationOnly);
    assert_eq!(
        first.transport,
        Some(ControlTransport::ProviderContinuation)
    );
    assert_eq!(first.state, ControlState::Queued);
    assert_eq!(first.message_id, Some(MessageId::from_bytes([8; 16])));
    assert!(first.reason.contains("durably saved"));

    let replay = execute("Inspect the failing path.").unwrap().into_receipt();
    assert_eq!(replay, first);
    let conflict = execute("Different instruction");
    assert!(matches!(
        conflict,
        Err(ControlError::Mutation { ref source, .. }) if source.code() == "operation_conflict"
    ));
    assert_eq!(deliveries.get(), 1);
}

#[test]
fn steer_now_flag_reaches_the_delivery_callback() {
    let f = Fixture::new();
    let route = control_route(Some(Harness::Command), LaunchKind::Lane);
    let lookup = move |_: &ControlInput, _: &Request<'_>| Ok(route.clone());
    let seen = std::cell::Cell::new(None);
    let delivery = |_, _: &OperationId, _: &str, now: bool, _: &Request<'_>| {
        seen.set(Some(now));
        Ok(MessageId::from_bytes([8; 16]))
    };
    let result = f
        .service()
        .with_control_lookup(&lookup)
        .with_steer_delivery(&delivery)
        .execute(steer_with("Inspect now", "steer-now", true), &f.cancel)
        .unwrap();
    assert!(matches!(result, ControlResult::Control { .. }));
    assert_eq!(seen.get(), Some(true));
}

#[test]
fn chair_mail_is_isolated_to_its_exact_session() {
    let f = Fixture::new();
    let route = || control_route(None, LaunchKind::Chair);
    // Both sessions run under one agent label, so they share one actor.
    control(
        &f,
        route(),
        chair_message("session-a", "for A only", "msg-a"),
    )
    .unwrap();
    control(
        &f,
        route(),
        chair_message("session-b", "for B only", "msg-b"),
    )
    .unwrap();
    let coordination = LocalCoordination::open(
        &f.root,
        f.identity.project,
        f.identity.inbox.actor,
        crate::test_support::observation_settings(),
        &f.clock,
        &ThreadPause,
        &f.cancel,
    )
    .unwrap();
    let budget = WaitBudget::cli(f.clock.mono_now(), 5).unwrap();
    let read = |session: Option<&str>, after: Option<i64>| match coordination
        .mail(
            MailInput::Read {
                extra: Default::default(),
                after,
                limit: 50,
                session: session.map(str::to_owned),
            },
            budget,
            &f.cancel,
        )
        .unwrap()
    {
        MailResult::Read { page, .. } => page.items,
        other => panic!("{other:?}"),
    };
    // The agent's own mailbox, which both sessions share, holds neither message.
    assert!(read(None, Some(0)).is_empty());
    let (a, b) = (
        read(Some("session-a"), Some(0)),
        read(Some("session-b"), Some(0)),
    );
    assert_eq!(a.len(), 1);
    assert!(a[0].message.body.contains("for A only"));
    assert_eq!(b.len(), 1);
    assert!(b[0].message.body.contains("for B only"));
    // B consumes its own mail. A's mail and durable cursor are untouched.
    coordination
        .mail(
            MailInput::MarkRead {
                extra: Default::default(),
                through: b[0].seq,
                session: Some("session-b".into()),
            },
            budget,
            &f.cancel,
        )
        .unwrap();
    assert!(read(Some("session-b"), None).is_empty());
    assert_eq!(read(Some("session-a"), None).len(), 1);
}

#[test]
fn unsupported_steer_refuses_before_any_side_effect() {
    let f = Fixture::new();
    for provider in provenant_records::ADAPTER_SPECS.iter().map(|spec| spec.id) {
        let route = control_route(Some(provider), LaunchKind::Lane);
        let receipt = control(&f, route, steer("slow down", "steer-1")).unwrap();
        assert_eq!(receipt.state, ControlState::Unsupported, "{provider:?}");
        assert_eq!(receipt.transport, None);
        assert_eq!(receipt.message_id, None);
    }
    // Nothing was recorded, so the ID is still free for a different request.
    let route = control_route(None, LaunchKind::Lane);
    let receipt = control(&f, route, steer("other text", "steer-1")).unwrap();
    assert_eq!(receipt.state, ControlState::Unsupported);
    assert!(mailbox(&f, f.identity.inbox.actor).is_empty());
}

// Spec: docs/specs/fabric.md#session-ready-steering
#[test]
fn unsupported_route_obeys_owner_fallback_before_delivery() {
    let f = Fixture::new();
    let route = control_route(Some(Harness::Command), LaunchKind::Lane);
    let lookup = move |_: &ControlInput, _: &Request<'_>| Ok(route.clone());
    let deliveries = std::cell::Cell::new(0);
    let delivery = |_, _: &OperationId, _: &str, _: bool, _: &Request<'_>| {
        deliveries.set(deliveries.get() + 1);
        Ok(MessageId::from_bytes([8; 16]))
    };
    let execute = |fallback| {
        f.service()
            .with_control_lookup(&lookup)
            .with_steer_delivery(&delivery)
            .with_steer_fallback(fallback)
            .execute(steer("continue", "fallback-choice"), &f.cancel)
            .unwrap()
    };
    let receipt = execute(crate::config::SteerFallback::Refuse).into_receipt();
    assert_eq!(receipt.state, ControlState::Unsupported);
    assert_eq!(receipt.support, ControlSupport::Unsupported);
    assert!(receipt.reason.contains("fallback is refuse"));
    assert_eq!(deliveries.get(), 0);
    let receipt = execute(crate::config::SteerFallback::FreshWithHandoff).into_receipt();
    assert_eq!(receipt.state, ControlState::Queued);
    assert_eq!(deliveries.get(), 1);
}

#[test]
fn control_text_is_bounded_and_nonblank() {
    let f = Fixture::new();
    let route = || control_route(None, LaunchKind::Chair);
    for text in [
        "".to_owned(),
        "  \n".to_owned(),
        "x".repeat(CONTROL_TEXT_BYTES + 1),
    ] {
        assert!(matches!(
            control(&f, route(), chair_message("session-a", &text, "msg-bad")),
            Err(ControlError::Invalid(_))
        ));
        assert!(matches!(
            control(&f, route(), steer(&text, "steer-bad")),
            Err(ControlError::Invalid(_))
        ));
    }
    let longest = "x".repeat(CONTROL_TEXT_BYTES);
    assert!(control(&f, route(), chair_message("session-a", &longest, "msg-max")).is_ok());
}

#[test]
fn control_is_refused_inside_a_lane_and_without_a_lookup() {
    let f = Fixture::new();
    let input = chair_message("session-a", "hello", "msg-lane");
    assert!(matches!(
        validate_request(&config(), true, &input),
        Err(ControlError::LaneMutation)
    ));
    assert!(matches!(
        f.call(input),
        Err(ControlError::Mutation { ref source, .. }) if source.code() == "control_unavailable"
    ));
}
