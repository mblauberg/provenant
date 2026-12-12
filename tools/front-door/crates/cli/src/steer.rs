//! Lane controls at the command line: the `steer` and `chair message` grammar,
//! the delivery of a steer through Run's owner, and the thin adapter that hands
//! a control to Fabric's `ControlService`.
use crate::metadata::CatalogueArg;
use crate::{Globals, QueueControlAction, fabric::Context};
use clap::{Args, ValueEnum};
use provenant_core::OperationId;
use provenant_fabric_runtime::control::{ControlError, ControlInput, ControlResult};
use provenant_records::{CommandError, CommandResult, Outcome, control::InteractionChannel};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Args)]
pub struct Steer {
    /// Attempt to steer, as NAME[/NODE[#N]]; a node steers its live attempt
    #[arg(value_name = "TARGET", catalog_graph_target())]
    pub target: crate::Target,
    /// Steering message
    #[arg(
        long,
        value_name = "TEXT",
        catalog_required_unless = "brief_file",
        catalog_required_unless = "explain",
        conflicts_with = "brief_file"
    )]
    pub brief: Option<String>,
    /// Read the message from a file, or from standard input given `-`
    #[arg(
        long,
        catalog_required_unless = "brief",
        catalog_required_unless = "explain",
        conflicts_with = "brief"
    )]
    pub brief_file: Option<PathBuf>,
    /// Interrupt through custody once the session identity is durable, then
    /// resume the same session with this text. The default queues the turn.
    #[arg(long)]
    pub now: bool,
    /// Show the effective delivery mode and its source without steering
    #[arg(long)]
    pub explain: bool,
    #[arg(long)]
    pub operation_id: Option<OperationId>,
    /// Compose this existing steer as a delivery queue fix control
    #[arg(long, value_enum, requires_all = ["queue_revision", "operation_id"])]
    pub queue_control: Option<QueueControlAction>,
    /// Current delivery queue graph revision
    #[arg(long, requires = "queue_control", catalog_u64_range = 0..)]
    pub queue_revision: Option<u64>,
}
#[derive(Clone, Debug, Args)]
pub struct ChairMessage {
    /// Registered chair session ID
    pub session: String,
    /// Read the message from standard input (at most 4 KiB; input must finish within 5 seconds)
    #[arg(long, required = true)]
    pub text_stdin: bool,
    #[arg(long, value_enum)]
    pub channel: Channel,
    #[arg(long)]
    pub operation_id: Option<OperationId>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Channel {
    Chat,
    Console,
    #[value(name = "phone_remote")]
    PhoneRemote,
    Cli,
    Unknown,
}

pub(crate) fn interaction_channel(channel: Channel) -> InteractionChannel {
    match channel {
        Channel::Chat => InteractionChannel::Chat,
        Channel::Console => InteractionChannel::Console,
        Channel::PhoneRemote => InteractionChannel::PhoneRemote,
        Channel::Cli => InteractionChannel::Cli,
        Channel::Unknown => InteractionChannel::Unknown,
    }
}

/// Resolve where a control request goes. A lane's adapter comes from its run
/// record alone; a chair is the exactly registered session of this host and
/// project. Callers cannot name the recipient.
pub fn resolve_control(
    edge: &crate::run::Edge<'_>,
    identity: &provenant_fabric_runtime::identity::Identity,
    input: &ControlInput,
) -> Result<provenant_fabric_runtime::control::ControlRoute, ControlError> {
    use provenant_fabric_runtime::control::ControlRoute;
    use provenant_records::control::LaunchKind;
    use provenant_workflow::session::{HostSessionId, SessionStore};
    match input {
        ControlInput::Steer { attempt, .. } => {
            let provider = crate::run::attempt_provider(edge, *attempt).map_err(|fail| {
                if fail.kind == provenant_run::ErrorKind::NotFound {
                    ControlError::Store(provenant_fabric_runtime::StoreError::NotFound)
                } else {
                    ControlError::TargetLookup(fail.message)
                }
            })?;
            Ok(ControlRoute {
                provider: provider
                    .and_then(|name| provenant_records::AdapterSpec::get(&name))
                    .map(|spec| spec.id),
                launch: LaunchKind::Lane,
                registered: false,
                target: attempt.to_string(),
            })
        }
        ControlInput::ChairMessage { session, .. } => {
            let id = HostSessionId::parse(session).map_err(|_| ControlError::Invalid("session"))?;
            let found = SessionStore::new(edge.roots.state.clone(), identity.project, id)
                .discovery()
                .map_err(|_| ControlError::OwnerUnavailable)?
                .ok_or(ControlError::Store(
                    provenant_fabric_runtime::StoreError::NotFound,
                ))?;
            let record = found.record;
            if record.host != identity.host || record.project_id != identity.project {
                return Err(ControlError::Conflict);
            }
            Ok(ControlRoute {
                provider: None,
                launch: LaunchKind::Chair,
                registered: true,
                target: format!("{}/{}/{}", record.host, record.project_id, session),
            })
        }
    }
}

/// Compose the typed notice that states what a `--now` steer will do before it
/// interrupts the live attempt. It names the delivery source and the fallback,
/// so the action is announced rather than discovered afterwards. It is a
/// warning value, never prose written to a stream: the sink prints it in human
/// mode and carries it in the envelope under `--json`.
/// Spec: docs/specs/cli.md#warnings-are-typed-values
fn compose_steer_restart_notice(
    fallback: provenant_fabric_runtime::config::SteerFallback,
    delivery_source: &str,
    fallback_source: &str,
) -> provenant_records::warning::Warning {
    use provenant_fabric_runtime::config::SteerFallback as F;
    let (name, behaviour) = match fallback {
        F::FreshWithHandoff => (
            "fresh_with_handoff",
            "if the provider session is unavailable, a fresh attempt continues with the accepted brief, prior handoff and steering instructions",
        ),
        F::Refuse => (
            "refuse",
            "if the provider session is unavailable, the steering text is retained without a successor",
        ),
    };
    provenant_records::warning::Warning::new(
        provenant_records::warning::STEER_INTERRUPTS_ATTEMPT,
        format!("steer will interrupt this attempt and resume its session; delivery=now (source: {delivery_source}); fallback={name} (source: {fallback_source}); {behaviour}"),
        provenant_records::provenance::Source {
            layer: provenant_records::provenance::Layer::Launch,
            origin: Some("--now".into()),
        },
    )
    .subject("steer restart")
}

/// Read the effective delivery sources for the pre-interrupt notice. A config
/// read failure never blocks the interrupt; the action goes unannounced rather
/// than refusing a steer the owner can still deliver.
pub fn steer_restart_notice(
    roots: &provenant_core::Roots,
) -> Option<provenant_records::warning::Warning> {
    let config = crate::config_reads::read_for(roots, "steer").ok()?;
    let delivery_source =
        crate::config_reads::setting_source(&config.origins, "domains.fabric.steer.delivery");
    let fallback_source =
        crate::config_reads::setting_source(&config.origins, "domains.fabric.steer.fallback");
    Some(compose_steer_restart_notice(
        config.domains.fabric.steer.fallback,
        &delivery_source,
        &fallback_source,
    ))
}

/// Route the notice through the typed warning seam. It must reach the user
/// before the live attempt is cancelled: the sink prints it as it arrives in
/// human mode, and holds it for the envelope under `--json`.
/// Spec: docs/specs/cli.md#warnings-are-typed-values
fn emit_notice(warning: &provenant_records::warning::Warning) {
    provenant_records::warning::warn(warning.clone());
}

/// Emit a notice, then take the action it describes. Isolated so ordering is
/// testable: the notice must reach the user before the live attempt is cancelled.
pub(crate) fn announce_before<E, S, R>(
    notice: Option<&provenant_records::warning::Warning>,
    emit: E,
    act: S,
) -> R
where
    E: FnOnce(&provenant_records::warning::Warning),
    S: FnOnce() -> R,
{
    if let Some(notice) = notice {
        emit(notice);
    }
    act()
}

/// Persist a steer with Run's owner. The text is durable for the next turn of
/// a running lane. Queued delivery (`now = false`) never interrupts the live
/// attempt; `now = true` announces the restart, then interrupts through custody
/// once the session identity is durable. The message identifier is stable
/// across replays.
pub fn deliver_steer(
    edge: &crate::run::Edge<'_>,
    identity: &provenant_fabric_runtime::identity::Identity,
    attempt: provenant_core::AttemptId,
    operation_id: &OperationId,
    text: &str,
    now: bool,
    call: &provenant_fabric_store::Request<'_>,
) -> Result<provenant_core::MessageId, ControlError> {
    let context = provenant_run::ExecutionContext {
        state_root: edge.roots.state.clone(),
        project_id: identity.project,
        actor_id: identity.inbox.actor,
        read_prompts: true,
    };
    let run_call = provenant_run::Request {
        clock: call.clock,
        cancel: call.cancel,
    };
    let store = provenant_run::RunStore::open(&context, &run_call)
        .map_err(|error| ControlError::Steer(error.to_string()))?;
    let record = store
        .record(attempt, &run_call)
        .map_err(|error| ControlError::Steer(error.to_string()))?;
    if record.context.as_ref().is_none_or(|context| {
        context.graph_id.is_none() || context.node_id.is_none() || context.attempt.is_none()
    }) {
        return Err(ControlError::SteerNoTurn);
    }
    if now
        && matches!(&record.state, provenant_run::AttemptState::Running { .. })
        && !store
            .steer_session_available(attempt, &run_call)
            .map_err(|error| ControlError::Steer(error.to_string()))?
    {
        // `--now` promises a same-session restart. Without a validated
        // session the interrupt would cancel the attempt and strand the text,
        // so refuse before writing an intent or a stop. Queued delivery has no
        // such gate: it always accepts a running lane. A replay of an already
        // accepted intent is still handled by `steer`.
        return Err(ControlError::SteerSessionUnavailable);
    }
    let notice = now.then(|| steer_restart_notice(edge.roots)).flatten();
    let outcome = announce_before(notice.as_ref(), emit_notice, || {
        if now {
            store.steer_now(attempt, operation_id.clone(), text, &run_call)
        } else {
            store.steer(attempt, operation_id.clone(), text, &run_call)
        }
    });
    match outcome {
        Ok(provenant_run::SteerReceipt::Queued { message_id })
        | Ok(provenant_run::SteerReceipt::AlreadyQueued { message_id }) => Ok(message_id),
        Ok(provenant_run::SteerReceipt::AlreadyTerminal { message_id }) => Ok(message_id),
        Err(error) => Err(ControlError::Steer(error.to_string())),
    }
}

/// Build the shared refusal for a control receipt that cannot be delivered.
pub fn unsupported_control_error(
    receipt: &provenant_records::control::ControlReceipt,
) -> CommandError {
    CommandError::new(
        provenant_records::control::CONTROL_UNSUPPORTED,
        receipt.refusal_message(),
        None,
        vec![provenant_records::command_result::NextStep::condition(
            provenant_records::control::CONTROL_UNSUPPORTED_REPAIR,
        )],
    )
}

/// The `HOST/ATTEMPT` reference of the resolved attempt while it is live.
/// Steering reaches only a running attempt; a settled one is refused.
pub fn live_steer_reference<'a>(
    checkpoint: &'a provenant_fabric_runtime::graph::GraphCheckpoint,
    resolved: &crate::target::Resolved,
) -> Result<&'a str, &'static str> {
    use provenant_fabric_runtime::graph::AttemptState;
    let reference = resolved
        .attempt_ref
        .as_deref()
        .ok_or("attempt has not launched yet; retry after launch resolves")?;
    checkpoint
        .nodes
        .iter()
        .filter(|node| resolved.node.as_deref() == Some(node.id.as_str()))
        .flat_map(|node| node.recorded_attempts())
        .find(|attempt| attempt.attempt_ref.as_deref() == Some(reference))
        .filter(|attempt| attempt.state != AttemptState::Terminal)
        .and_then(|attempt| attempt.attempt_ref.as_deref())
        .ok_or("target attempt has settled; steering reaches only a live attempt")
}

#[allow(clippy::disallowed_methods)]
fn read_message() -> Result<String, Error> {
    let bytes = provenant_os::sys::hook_io::read_stdin(
        provenant_records::control::CONTROL_TEXT_BYTES,
        std::time::Instant::now() + std::time::Duration::from_secs(5),
    )
    .map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => Error::Input("piped message input timed out after 5 seconds"),
        io::ErrorKind::FileTooLarge => Error::Input("piped message exceeds 4 KiB"),
        _ => Error::Io(error),
    })?;
    String::from_utf8(bytes)
        .map_err(|_| Error::Input("message text must be UTF-8 and at most 4 KiB"))
}

/// A control the command line hands to Fabric. A new control is one more
/// variant here and one more `ControlInput` variant; the edge below is shared.
pub enum ControlCommand {
    ChairMessage(ChairMessage),
}
impl ControlCommand {
    fn input(self) -> Result<ControlInput, Error> {
        Ok(match self {
            Self::ChairMessage(args) => ControlInput::ChairMessage {
                extra: Default::default(),
                session: args.session,
                text: read_message()?,
                channel: interaction_channel(args.channel),
                operation_id: args.operation_id,
            },
        })
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Setup(#[from] crate::fabric::EdgeError),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    Input(&'static str),
    #[error("{0}")]
    NoProject(String),
}
impl Error {
    fn outcome_code(&self) -> (Outcome, &'static str) {
        match self {
            Self::Control(error) => (
                match error.code() {
                    "invalid_input" | "not_found" => Outcome::Invalid,
                    "conflict" | "operation_conflict" | "lane_coordination_refused" => {
                        Outcome::Refused
                    }
                    "cancelled" => Outcome::Cancelled,
                    _ => Outcome::Error,
                },
                error.code(),
            ),
            Self::Input(_) => (Outcome::Invalid, "invalid_input"),
            Self::NoProject(_) => (Outcome::Error, "no_project"),
            _ => (Outcome::Error, "control_unavailable"),
        }
    }
}

fn no_project(cwd: &Path, cause: impl std::fmt::Display) -> Error {
    Error::NoProject(format!(
        "No project could be resolved from {}: {cause}",
        cwd.display()
    ))
}

fn execute(
    command: ControlCommand,
    roots: provenant_core::Roots,
    home: &Path,
    cwd: &Path,
) -> Result<ControlResult, Error> {
    let input = command.input()?;
    if crate::fabric::in_lane() {
        return Err(ControlError::LaneMutation.into());
    }
    input.validate()?;
    // A control needs this host's identity before it opens a project.
    provenant_config::lookup_host(&roots).map_err(crate::fabric::EdgeError::from)?;
    let context = match Context::open(roots.clone(), home, cwd) {
        Ok(context) => context,
        Err(crate::fabric::EdgeError::Utility(
            provenant_confinement::utility::UtilityError::InvalidOperationValue,
        )) if cwd == Path::new("/") => {
            return Err(no_project(
                cwd,
                "the filesystem root cannot identify a project",
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let clock = provenant_os::clock::SystemClock;
    Ok(provenant_fabric_runtime::control::execute(
        &context.roots.state,
        &context.identity,
        &context.config,
        context.in_lane,
        &clock,
        input,
        &provenant_core::CancelToken::new(),
        // Assets only redirect lane state, which a chair message never reaches.
        &|input, _| {
            resolve_control(
                &crate::run::Edge {
                    roots: &context.roots,
                    home,
                    assets: home,
                    cwd,
                },
                &context.identity,
                input,
            )
        },
        None,
    )?)
}

#[allow(
    clippy::disallowed_methods,
    reason = "the binary edge's output seam writes the command result to stdout and diagnostics to stderr"
)]
pub fn run(
    command: ControlCommand,
    path: &str,
    globals: &Globals,
    roots: &provenant_core::Roots,
    home: &Path,
    cwd: &Path,
) -> u8 {
    let mut result = match execute(command, roots.clone(), home, cwd) {
        Ok(data) => match data.unsupported_control().map(unsupported_control_error) {
            // Refused before any side effect; the receipt still names the reason.
            Some(error) => {
                let mut result = CommandResult::new(path, Outcome::Refused, Some(data));
                result.error = Some(error);
                result
            }
            None => CommandResult::new(path, Outcome::Ok, Some(data)),
        },
        Err(error) => {
            let (status, code) = error.outcome_code();
            let cause = match &error {
                Error::NoProject(cause) => Some(cause.clone()),
                _ => None,
            };
            let repair: String = match &error {
                Error::Control(ControlError::Mutation { operation_id, source }) if matches!(source.code(), "busy" | "cancelled" | "control_unavailable") => format!(
                    "Retry the same request with --operation-id {operation_id}; preserve its original content."
                ),
                Error::Control(error) if matches!(error.code(), "conflict" | "operation_conflict") => "Use a new --operation-id, or resend the identical message to replay the original receipt.".into(),
                Error::NoProject(_) => "Run from a project directory.".into(),
                _ => "Inspect the reported error, resolve its cause, then retry the command.".into(),
            };
            let mut result = CommandResult::new(path, status, None);
            result.error = Some(CommandError::new(
                code,
                error.to_string(),
                cause.as_deref(),
                vec![provenant_records::command_result::NextStep::condition(
                    repair,
                )],
            ));
            result
        }
    };
    let human = match result
        .data
        .as_ref()
        .map(serde_json::to_string_pretty)
        .transpose()
    {
        Ok(text) => text.unwrap_or_default(),
        Err(_) => return 3,
    };
    let mode = globals.render_mode(&human, false, None);
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    match crate::render_command_result(
        &mut result,
        mode,
        |value| crate::fabric::publish(value, roots),
        crate::OverflowPolicy::Proceed,
    ) {
        Ok(status) => crate::exit_status(&status),
        Err(_) => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steer_reaches_only_the_resolved_live_attempt() {
        use crate::target::{Target, Want, resolve};
        use provenant_fabric_runtime::graph::{AttemptState, GraphCheckpoint};
        let host = provenant_core::HostId::from_bytes([1; 16]);
        let reference =
            |n: u8| format!("{host}/{}", provenant_core::AttemptId::from_bytes([n; 16]));
        let attempt = |n: u8, state: &str| {
            serde_json::json!({
            // Each attempt carries its own WorkKey number; `#N` names it.
            "key":{"graph_id":"g", "node_id":"task", "route_index":0, "attempt": n},
            "launched":true, "route":{"alias":"senior"}, "state":state,
            "attempt_ref":reference(n), "outcome":null, "launch_actor":"fixture"})
        };
        let mut checkpoint: GraphCheckpoint = serde_json::from_value(serde_json::json!({
            "schema_version":1, "graph_id":"g", "plan_digest":"digest",
            "nodes":[{"id":"task", "state":"running", "worktree":null,
                "attempts":[attempt(1, "terminal"), attempt(2, "running")]}]
        }))
        .unwrap();
        let steer = |checkpoint: &GraphCheckpoint, spelling: &str| {
            let resolved = resolve(
                &Target::parse(spelling).unwrap(),
                Want::Attempt { settled: false },
                || vec!["g".to_owned()],
                |_| Ok::<_, ()>(Some(checkpoint.clone())),
            )
            .unwrap();
            live_steer_reference(checkpoint, &resolved).map(str::to_owned)
        };
        assert_eq!(steer(&checkpoint, "g"), Ok(reference(2)));
        assert_eq!(steer(&checkpoint, "g/task#2"), Ok(reference(2)));
        assert!(steer(&checkpoint, "g/task#1").is_err());
        checkpoint.nodes[0].attempts[1].state = AttemptState::Terminal;
        assert!(steer(&checkpoint, "g/task").is_err());
        checkpoint.nodes[0].attempts[1].attempt_ref = None;
        assert!(steer(&checkpoint, "g/task").is_err());
    }
}

#[cfg(test)]
mod unsupported_receipt_tests {
    #[test]
    fn unsupported_control_has_the_shared_code_message_and_retry_alternative() {
        use provenant_records::control::*;
        let receipt = ControlReceipt {
            extra: Default::default(),
            operation_id: "steer-refusal".parse().unwrap(),
            control: ControlKind::Steer,
            target: "attempt".into(),
            launch: LaunchKind::Lane,
            support: ControlSupport::Unsupported,
            transport: None,
            state: ControlState::Unsupported,
            reason: "no live control path".into(),
            message_id: None,
        };
        let error = super::unsupported_control_error(&receipt);
        assert_eq!(error.code, CONTROL_UNSUPPORTED);
        assert_eq!(error.message, receipt.refusal_message());
        assert!(error.message.contains("retry"));
        assert_eq!(
            error
                .next
                .first()
                .map(|step| step.display_text())
                .as_deref(),
            Some(CONTROL_UNSUPPORTED_REPAIR)
        );
    }
}

#[cfg(test)]
mod steer_notice_tests {
    // Spec: docs/specs/fabric.md#session-ready-steering
    #[test]
    fn steer_notice_is_one_line_naming_the_delivery_source_and_fallback() {
        use provenant_fabric_runtime::config::SteerFallback as F;
        let delivery_source = "config.toml (domains.fabric.steer.delivery)";
        let fallback_source = "config.toml (domains.fabric.steer.fallback)";
        for (fallback, name) in [
            (F::FreshWithHandoff, "fresh_with_handoff"),
            (F::Refuse, "refuse"),
        ] {
            let notice =
                super::compose_steer_restart_notice(fallback, delivery_source, fallback_source);
            // Spec: docs/specs/cli.md#warnings-are-typed-values
            assert_eq!(
                notice.code.as_ref(),
                provenant_records::warning::STEER_INTERRUPTS_ATTEMPT.as_str()
            );
            assert_eq!(
                notice.source,
                provenant_records::provenance::Source {
                    layer: provenant_records::provenance::Layer::Launch,
                    origin: Some("--now".into()),
                }
            );
            assert!(
                !notice.message.contains('\n'),
                "notice must be a single line"
            );
            assert!(notice.message.starts_with("steer will interrupt"));
            assert!(
                notice.message.contains(&format!("fallback={name}")),
                "{notice:?}"
            );
            assert!(notice.message.contains(delivery_source), "{notice:?}");
            assert!(notice.message.contains(fallback_source), "{notice:?}");
        }
    }

    // Spec: docs/specs/cli.md#warnings-are-typed-values
    #[test]
    fn steer_notice_travels_through_the_typed_warning_seam() {
        use provenant_fabric_runtime::config::SteerFallback as F;
        let warning = super::compose_steer_restart_notice(
            F::Refuse,
            "compiled defaults (domains.fabric.steer.delivery)",
            "compiled defaults (domains.fabric.steer.fallback)",
        );
        let ((), captured) = provenant_records::warning::capture(|| super::emit_notice(&warning));
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0].code.as_ref(),
            provenant_records::warning::STEER_INTERRUPTS_ATTEMPT.as_str()
        );
        assert_eq!(
            captured[0].source,
            provenant_records::provenance::Source {
                layer: provenant_records::provenance::Layer::Launch,
                origin: Some("--now".into()),
            }
        );
        assert_eq!(captured[0].message, warning.message);
    }

    #[test]
    fn fallback_line_is_emitted_before_the_cancel() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let notice = provenant_records::warning::Warning::new(
            provenant_records::warning::STEER_INTERRUPTS_ATTEMPT,
            "steer will interrupt this attempt",
            provenant_records::provenance::Source {
                layer: provenant_records::provenance::Layer::Launch,
                origin: Some("--now".into()),
            },
        );
        let result = super::announce_before(
            Some(&notice),
            |warning| {
                events
                    .borrow_mut()
                    .push(format!("notice:{}", warning.message))
            },
            || {
                events.borrow_mut().push("cancel:steered".into());
                "receipt"
            },
        );
        assert_eq!(result, "receipt");
        let events = events.into_inner();
        assert_eq!(events.len(), 2);
        assert!(events[0].starts_with("notice:"), "{events:?}");
        assert_eq!(events[1], "cancel:steered", "{events:?}");
    }
}
