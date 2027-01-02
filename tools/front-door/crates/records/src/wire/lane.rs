//! Shared lane projection for CLI and Fabric observations.
use super::schema::{
    any, array, boolean, choices, integer, nullable, number, object, open_object, string, unsigned,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// A field and its schema are declared together so generation cannot drift.
macro_rules! lane_row {
    (required { $( $name:ident : $ty:ty => $schema:expr; )* } optional { $( $opt:ident : $oty:ty => $oschema:expr; )* }) => {
        /// One projected lane (attempt).
        #[derive(Debug, Clone, PartialEq, Serialize)]
        pub struct LaneRow {
            $(pub $name: $ty,)*
            $(#[serde(skip_serializing_if = "Option::is_none")] pub $opt: Option<$oty>,)*
        }
        /// Schema generated from the same lane field declarations.
        pub fn lane_row_schema() -> Value {
            object(&[$((stringify!($name), $schema),)*], &[$((stringify!($opt), $oschema),)*])
        }
    }
}

fn token_budget_usage_schema() -> Value {
    object(
        &[
            ("unit", string()),
            ("unit_detail", string()),
            ("limit", unsigned()),
            (
                "source",
                choices(&["default", "host", "project", "template", "tier", "launch"]),
            ),
            ("counted", nullable(unsigned())),
            ("reported_input", nullable(unsigned())),
            ("basis", choices(&["attempt", "session"])),
        ],
        &[("notice", nullable(string()))],
    )
}

fn settlement_class_schema() -> Value {
    let mut schema = choices(&[]);
    schema["enum"] = json!(crate::run::SettlementClass::ALL);
    schema
}

fn terminal_cause_schema() -> Value {
    use crate::run::CauseKind;
    let mut scalar = choices(&[]);
    scalar["enum"] = json!(
        CauseKind::ALL
            .iter()
            .filter(|cause| { !matches!(cause, CauseKind::ProviderCaptureDefect { .. }) })
            .collect::<Vec<_>>()
    );
    json!({"oneOf": [scalar, object(&[("provider_capture_defect",
        object(&[("line", unsigned())], &[]))], &[])]})
}

lane_row! {
    required {
        project_id: String => string();
        graph: String => string();
        node: String => string();
        attempt_id: String => string();
        attempt_number: u64 => unsigned();
        retry_of: Option<String> => nullable(string());
        superseded_by: Option<String> => nullable(string());
        settlement_class: Option<crate::run::SettlementClass> => nullable(settlement_class_schema());
        state: String => string();
        presence: Option<LanePresence> => nullable(choices(&["live", "unattended", "unknown", "settling"]));
        recorded_state: Option<String> => nullable(string());
        exit_code: Option<i64> => nullable(integer());
        reason: Option<String> => nullable(string());
        settlement: Option<LaneSettlement> => nullable(object(&[("reason", nullable(string()))], &[]));
        lane_class: Option<String> => nullable(string());
        waiting_for: Option<String> => nullable(string());
        requested_route: Value => any();
        applied_route: Value => any();
        skipped_routes: Value => any();
        account: Value => any();
        observed_route: Value => any();
        queued_at: Value => any();
        started_at: Value => any();
        priority: Option<i64> => nullable(integer());
        finished_at: Value => any();
        last_output_at: Value => any();
        first_output_at: Value => any();
        last_event_at: Value => any();
        runtime_deadline: Value => any();
        overdue: Option<bool> => nullable(boolean());
        stale: Option<bool> => nullable(boolean());
        signals: Value => any();
        usage: Value => any();
        delivery_id: Option<String> => nullable(string());
        read_only_writable: Value => nullable(array(nullable(super::schema::worktree_path())));
        git_grants_digest: Option<String> => nullable(string());
        head: Option<String> => nullable(string());
        protected_paths: Value => nullable(array(super::schema::worktree_path()));
        delivery: Value => any();
        continuation: Value => any();
        cache_read_share: Option<f64> => nullable(number());
        result_path: Value => nullable(super::schema::worktree_path());
        transcript: Option<LaneTranscript> => nullable(object(&[("adapter", string()), ("session", string()), ("path", nullable(super::schema::worktree_path()))], &[]));
    }
    optional {
        steering: crate::run::SteeringStatus => object(&[
            ("state", choices(&["queued", "resumed", "not_continued"])),
            ("operations", array(object(&[("operation_id", string()), ("message_id", string())], &[]))),
            ("successor", nullable(string())),
        ], &[("cause", choices(&["session_unavailable", "session_mismatch", "session_proof_incomplete", "terminal_stop", "continuation_refused"])), ("fresh_session", boolean())]);
        git_import_failure: Value => object(&[("reason", string()), ("head", nullable(string())), ("retained_objects", nullable(super::schema::worktree_path()))], &[]);
        stop_work: crate::run::StopWorkSummary => object(&[
            ("schema_version", unsigned()),
            ("trigger", choices(&["wall_deadline", "token_budget", "explicit_cancellation", "steered", "context_handoff"])),
            ("push", choices(&["not_granted", "not_attempted", "not_needed", "pushed", "failed"])),
        ], &[("head", string()), ("ahead", unsigned()), ("dirty_paths", unsigned())]);
        warnings: Vec<String> => array(string());
        write_grants: Value => nullable(array(grant_schema()));
        cause: crate::run::CauseKind => terminal_cause_schema();
        host: String => string();
        title: String => string();
        requested_priority: i64 => integer();
        limits: Value => any();
        budget_usage: crate::TokenBudgetUsage => nullable(token_budget_usage_schema());
        provider_seconds: f64 => nullable(number());
        handoff: Value => any();
        provider_error: String => string();
        payload: String => choices(&["evicted"]);
        capabilities: Value => array(object(&[("name", string()), ("source", string())], &[]));
        provenant_version: String => string();
        release_source_digest: String => string();
        attempt_directory: crate::StructuredPathWire => nullable(super::schema::worktree_path());
        child_command: String => nullable(string());
        last_event_source: LastEventSource => nullable(choices(&["output", "started", "queued"]));
        // The macro grammar matches field declarations only, not outer doc
        // comments; `stalled` is documented on `LaneProjectionFacts` below.
        // True when a live running attempt has exceeded its
        // silence threshold. Never set from the queued fallback.
        stalled: bool => boolean();
    }
}

pub(super) fn grant_schema() -> Value {
    let mut grant = open_object();
    grant["properties"] = serde_json::json!({"path": nullable(super::schema::worktree_path())});
    grant["required"] = serde_json::json!(["path"]);
    grant
}

impl LaneRow {
    /// Project the full safe cause, remedy and note for structured results.
    pub fn state_and_reason(state: &crate::run::AttemptState) -> (String, Option<String>) {
        Self::state_diagnostic(state, true)
    }

    /// Project a short label for human status rows, without per-lane notes.
    pub fn state_and_label(state: &crate::run::AttemptState) -> (String, Option<String>) {
        Self::state_diagnostic(state, false)
    }

    fn state_diagnostic(
        state: &crate::run::AttemptState,
        detail: bool,
    ) -> (String, Option<String>) {
        use crate::run::AttemptState;
        if let Some(stop) = state.stop()
            && let Err(error) = stop.handoff_result()
            && let AttemptState::Terminal { outcome, .. } = state
        {
            return (
                serde_json::to_value(outcome)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                Some(crate::diagnostic::safe_text(&error.to_string())),
            );
        }
        match state {
            AttemptState::Terminal {
                outcome,
                reason,
                cause,
                terminal_note,
                ..
            } => (
                serde_json::to_value(outcome)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                // A refusal that recorded no cause is reported as unrecorded, never
                // as an access-policy refusal the host did not observe.
                cause
                    .or_else(|| {
                        (*outcome == crate::run::Outcome::Rejected)
                            .then_some(crate::run::CauseKind::Unrecorded)
                    })
                    .map(|cause| cause.diagnostic(detail))
                    .or_else(|| {
                        (reason.is_some() || *outcome != crate::run::Outcome::Succeeded)
                            .then(|| outcome.diagnostic_reason().to_owned())
                    })
                    // The note is Provenant's own text (a retry decision, a
                    // configured executable or the refusal an interrupted
                    // publication sealed) or a blocked handoff's note, never
                    // the provider's answer.
                    .map(|safe| match terminal_note.as_deref() {
                        Some(note) if detail && !note.is_empty() => {
                            format!("{safe}; {}", crate::diagnostic::safe_text(note))
                        }
                        _ => safe,
                    }),
            ),
            other => (
                serde_json::to_value(other)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("state")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default(),
                None,
            ),
        }
    }
}

/// Facts observed at the edge; absent observations stay unavailable.
#[derive(Default)]
pub struct LaneProjectionFacts {
    pub superseded_by: Option<provenant_core::AttemptId>,
    pub waiting_for: Option<String>,
    pub lane_class: Option<String>,
    pub overdue: Option<bool>,
    pub stale: Option<bool>,
    pub presence: Option<LanePresence>,
    pub result_path: Option<crate::StructuredPathWire>,
    pub transcript: Option<LaneTranscript>,
    /// Most recent observed activity event: last output, else launch, else queue.
    pub last_event_at: Option<provenant_core::WallTime>,
    /// Which observation supplied `last_event_at`, so a quiet writer's stale
    /// timestamp is not mistaken for a fresh heartbeat.
    pub last_event_source: Option<LastEventSource>,
    /// Silence since last output or provider start past the configured threshold.
    pub stalled: Option<bool>,
    /// Host-local attempt directory; never projected across a peer boundary.
    pub attempt_directory: Option<crate::StructuredPathWire>,
    /// Masked, bounded argv of the writer's current child command.
    pub child_command: Option<String>,
    pub cache_read_share: Option<f64>,
    pub provider_seconds: Option<f64>,
    pub host: Option<String>,
    pub git_import_head: Option<String>,
    pub retained_git_objects: Option<crate::StructuredPathWire>,
    /// Retention evicted the attempt's bulk payload; its records remain.
    pub payload_evicted: bool,
}

/// Current native liveness observation for a durable attempt state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanePresence {
    Live,
    Unattended,
    Unknown,
    Settling,
}

/// Which observation supplied an attempt's newest event time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LastEventSource {
    Output,
    Started,
    Queued,
}

fn project_route(route: Option<&crate::run::RouteRecord>) -> Value {
    let mut value = json!(route);
    let Some(skills) = value.get_mut("user_skills") else {
        return value;
    };
    let path = |value: &mut Value| {
        let Some(text) = value.as_str() else {
            return;
        };
        let path = std::path::Path::new(text);
        let projected = if path.is_absolute() {
            crate::StructuredPathWire::from_path(path).ok()
        } else if text.starts_with('~') {
            None
        } else {
            provenant_core::RelativePath::parse(path)
                .ok()
                .and_then(|relative| crate::StructuredPathWire::from_relative(&relative).ok())
        };
        *value = json!(projected);
    };
    if let Some(directory) = skills.get_mut("directory") {
        path(directory);
    }
    if let Some(warnings) = skills.get_mut("warnings").and_then(Value::as_array_mut) {
        for warning in warnings {
            if let Some(value) = warning.get_mut("path") {
                path(value);
            }
        }
    }
    value
}

impl LaneRow {
    /// Project a retained attempt with explicitly supplied observations.
    pub fn project(lane: &crate::run::AttemptRecord, facts: LaneProjectionFacts) -> Self {
        use crate::run::AttemptState;
        let (mut state, mut terminal_reason) = Self::state_and_reason(&lane.state);
        let recorded_state = state.clone();
        // Build identity is read from the attempt's own trace, never from the
        // current binary: an old attempt may predate an observation, and an
        // upgrade must not rewrite the build that actually ran it.
        let telemetry = crate::telemetry_context::TelemetryContext::from_trace(&lane.trace);
        if let Some(presence) = facts.presence
            && !matches!(lane.state, AttemptState::Terminal { .. })
        {
            state = match presence {
                LanePresence::Live => "running",
                LanePresence::Unattended => "unattended",
                LanePresence::Unknown => "unknown",
                LanePresence::Settling => "settling",
            }
            .to_owned();
            if presence != LanePresence::Live {
                // A peer-owned graph lives in the peer's state root, so its key
                // is a target `reconcile` resolves on that host and nowhere
                // else. Name the host beside the target; a hint that omits it
                // sends the reader to a NOT_FOUND in their own project.
                let target = lane.key.to_string();
                let peer_host = lane
                    .peer
                    .peer_graph
                    .as_ref()
                    .filter(|graph| graph.graph_id == lane.key.graph())
                    .map(|graph| format!(" on host {}", graph.host));
                let on_host = peer_host.as_deref().unwrap_or("");
                terminal_reason = Some(match presence {
                    LanePresence::Unattended => format!(
                        "the writer process is gone; run `provenant reconcile {target}`{on_host} to settle the attempt before retrying"
                    ),
                    LanePresence::Unknown => format!(
                        "the writer process state cannot be verified; run `provenant reconcile {target}`{on_host} to inspect recovery before retrying"
                    ),
                    // Recovery may still be pacing a retry, or it may have
                    // stopped at the recorded failure budget. Never promise an
                    // automatic retry here; the settlement diagnostic below
                    // says which case holds and names the clearing command.
                    LanePresence::Settling => {
                        "the writer exited; settlement recovery is outstanding".to_owned()
                    }
                    LanePresence::Live => unreachable!(),
                });
            }
        }
        // Settlement reasons are closed, locally recorded facts, unlike the
        // terminal state's free text, which can contain provider output.
        if let Some(reason) = lane.settlement_class
            && matches!(
                lane.state,
                AttemptState::Terminal {
                    outcome: crate::run::Outcome::Succeeded
                        | crate::run::Outcome::ReviewRequired
                        | crate::run::Outcome::Uncommitted,
                    ..
                }
            )
        {
            use crate::run::SettlementClass;
            let detail = match reason {
                SettlementClass::HandoffMalformed => Some(
                    "the lane finished with a malformed handoff; inspect its field diagnostics",
                ),
                SettlementClass::HandoffMissing => {
                    Some("the lane finished without a handoff; inspect its result")
                }
                SettlementClass::EmptyResult => {
                    Some(crate::run::CauseKind::EmptyWriterResult.detail())
                }
                SettlementClass::DeclaredStop => match &lane.state {
                    AttemptState::Terminal {
                        cause: Some(crate::run::CauseKind::StoppedNoWork),
                        ..
                    } => Some(crate::run::CauseKind::StoppedNoWork.detail()),
                    _ => Some("the lane stopped with work remaining; inspect its result"),
                },
                SettlementClass::ProviderStop => {
                    Some("the provider stopped early; inspect its result and resume if needed")
                }
                SettlementClass::UncommittedWork => {
                    Some("the writer has uncommitted changes; preserve or commit the edits")
                }
                SettlementClass::StrayWork => Some(
                    "the primary checkout moved with work no launch ref or other worktree reaches; the lane's work may be in the primary checkout",
                ),
                _ => None,
            };
            if let Some(detail) = detail {
                terminal_reason = Some(detail.to_owned());
            }
        }
        if let Some(stop) = lane.state.stop()
            && let Err(error) = stop.handoff_result()
        {
            terminal_reason = Some(crate::diagnostic::safe_text(&error.to_string()));
        }
        if matches!(
            lane.state,
            AttemptState::Terminal {
                outcome: crate::run::Outcome::Lost | crate::run::Outcome::Unsettled,
                ..
            }
        ) && !matches!(
            lane.state,
            AttemptState::Terminal {
                outcome: crate::run::Outcome::Unsettled,
                cause: Some(crate::run::CauseKind::ProviderCaptureDefect { .. }),
                ..
            }
        ) {
            terminal_reason = Some(format!(
                "the lane outcome is uncertain; inspect `provenant status {}` before retrying",
                lane.key
            ));
        }
        let git_import_failure =
            lane.settlement_receipts
                .as_ref()
                .and_then(|receipts| match &receipts.git_import {
                    crate::run::EffectDisposition::Failed {
                        reason,
                        retryable: false,
                    } if matches!(lane.state, AttemptState::Terminal { .. }) => Some(reason),
                    _ => None,
                });
        if let Some(reason) = git_import_failure {
            state = "failed".into();
            let mut detail = format!(
                "lane Git import failed: {}; the lane's commits may not have reached its branch",
                crate::diagnostic::safe_text(reason)
            );
            if let Some(head) = &facts.git_import_head {
                detail.push_str(&format!("; head commit {head}"));
            }
            if let Some(objects) = facts
                .retained_git_objects
                .as_ref()
                .and_then(|path| path.to_path_buf().ok())
            {
                detail.push_str(&format!(
                    "; retained objects at {}",
                    crate::diagnostic::safe_text(&objects.display().to_string())
                ));
            }
            terminal_reason = Some(detail);
        }
        let (exit_code, finished_at) = match &lane.state {
            AttemptState::Terminal {
                exit_code,
                finished_at,
                ..
            } => (*exit_code, Some(*finished_at)),
            _ => (None, None),
        };
        let reason = terminal_reason
            .clone()
            .or_else(|| facts.waiting_for.clone());
        let waiting_for = facts.waiting_for.clone();
        let write_grants: Vec<Value> =
            lane.write_grants
                .iter()
                .map(|grant| {
                    let mut value = json!(grant);
                    value["path"] =
                        json!(
                            grant.path.to_path_buf().ok().and_then(|path| {
                                crate::StructuredPathWire::from_path(&path).ok()
                            })
                        );
                    value
                })
                .collect();
        let read_only_writable: Vec<Value> = lane
            .read_only_writable
            .iter()
            .map(|path| {
                let relative = provenant_core::RelativePath::parse(path).ok();
                json!(
                    relative
                        .as_ref()
                        .and_then(|path| { crate::StructuredPathWire::from_relative(path).ok() })
                )
            })
            .collect();
        let protected_paths: Vec<_> = lane
            .protected_paths
            .iter()
            .map(crate::StructuredPathWire::from_wire)
            .collect();
        let mut delivery = json!(lane.delivery);
        if let Some(acceptance) = lane
            .delivery
            .as_ref()
            .and_then(|delivery| delivery.review_acceptance.as_ref())
        {
            delivery["review_acceptance"]["protected_paths"] = json!(
                acceptance
                    .protected_paths
                    .iter()
                    .map(crate::StructuredPathWire::from_wire)
                    .collect::<Vec<_>>()
            );
        }
        let settlement =
            matches!(lane.state, AttemptState::Terminal { .. }).then_some(LaneSettlement {
                reason: terminal_reason,
            });
        let recorded_state =
            (facts.presence.is_some() && state != recorded_state).then_some(recorded_state);
        Self {
            project_id: lane.project_id.to_string(),
            graph: lane.key.graph().to_owned(),
            node: lane.key.node().to_owned(),
            attempt_id: lane.attempt_id.to_string(),
            attempt_number: lane.attempt_number,
            retry_of: lane.retry_of.map(|id| id.to_string()),
            superseded_by: facts
                .superseded_by
                .or(lane.superseded_by)
                .map(|id| id.to_string()),
            git_import_failure: git_import_failure.map(|reason| {
                json!({
                    "reason": crate::diagnostic::safe_text(reason),
                    "head": facts.git_import_head,
                    "retained_objects": facts.retained_git_objects,
                })
            }),
            stop_work: lane.stop_work.clone(),
            warnings: (!lane.warnings.is_empty()).then(|| lane.warnings.clone()),
            settlement_class: if git_import_failure.is_some() {
                Some(crate::run::SettlementClass::Failed)
            } else {
                lane.settlement_class
            },
            cause: if git_import_failure.is_some() {
                Some(crate::run::CauseKind::SettlementFailure)
            } else {
                match &lane.state {
                    AttemptState::Terminal { cause, .. } => *cause,
                    _ => None,
                }
            },
            state,
            presence: facts.presence,
            recorded_state,
            exit_code,
            reason,
            settlement,
            lane_class: facts.lane_class,
            waiting_for,
            requested_route: json!(lane.requested_route),
            host: facts.host,
            applied_route: project_route(lane.applied_route.as_ref()),
            skipped_routes: Value::Array(
                lane.skipped_routes
                    .iter()
                    .map(|route| {
                        let diagnostic = route.diagnostic();
                        json!({
                            "route": crate::diagnostic::safe_text(&route.route),
                            "kind": route.kind,
                            "cause": route.cause,
                            "code": diagnostic.code,
                            "category": diagnostic.category,
                            "detail": diagnostic.detail,
                            "next": diagnostic.next,
                        })
                    })
                    .collect(),
            ),
            account: json!(
                lane.applied_route
                    .as_ref()
                    .and_then(|route| route.account_label.as_deref())
            ),
            observed_route: project_route(lane.observed_route.as_ref()),
            queued_at: json!(lane.queued_at),
            started_at: json!(lane.started_at),
            priority: lane.priority.map(i64::from),
            finished_at: json!(finished_at),
            last_output_at: json!(lane.last_output_at),
            first_output_at: json!(lane.first_output_at),
            last_event_at: json!(facts.last_event_at),
            last_event_source: facts.last_event_source,
            stalled: facts.stalled,
            runtime_deadline: json!(lane.runtime_deadline),
            overdue: facts.overdue,
            stale: facts.stale,
            signals: json!(lane.signals),
            usage: json!(lane.usage),
            delivery_id: lane.delivery_id.map(|id| id.to_string()),
            write_grants: Some(json!(write_grants)),
            read_only_writable: json!(read_only_writable),
            git_grants_digest: lane.git_grants_digest.map(|digest| digest.to_string()),
            head: lane.head.map(|head| head.to_string()),
            protected_paths: json!(protected_paths),
            delivery,
            continuation: json!(lane.continuation),
            steering: lane.steering.clone(),
            cache_read_share: facts.cache_read_share,
            result_path: json!(facts.result_path),
            transcript: facts.transcript,
            attempt_directory: facts.attempt_directory,
            child_command: facts.child_command,
            title: lane.title.clone(),
            requested_priority: lane
                .requested_priority
                .filter(|priority| Some(i32::from(*priority)) != lane.priority)
                .map(i64::from),
            provider_seconds: facts.provider_seconds,
            limits: lane.limits.as_ref().map(|limits| json!(limits)),
            budget_usage: lane.limits.as_ref().and_then(|limits| {
                limits.budget_usage(
                    &lane.usage,
                    lane.applied_route
                        .as_ref()
                        .and_then(|route| route.provider.as_deref()),
                )
            }),
            handoff: lane.state.stop().map(|stop| json!(stop.handoff_result())),
            provider_error: None,
            capabilities: None,
            payload: facts.payload_evicted.then(|| "evicted".to_owned()),
            provenant_version: telemetry
                .as_ref()
                .and_then(|context| context.provenant_version.as_ref())
                .map(|observation| observation.value.clone()),
            release_source_digest: telemetry
                .as_ref()
                .and_then(|context| context.release_source_digest.as_ref())
                .map(|observation| observation.value.clone()),
        }
    }
}

/// The settled record's reason.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaneSettlement {
    pub reason: Option<String>,
}

/// A pointer to the provider's own transcript; never a copy.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaneTranscript {
    pub adapter: String,
    pub session: String,
    pub path: Option<crate::StructuredPathWire>,
}

/// Lane lists and their optional command-specific observations.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaneList {
    pub lanes: Vec<LaneRow>,
    pub next_cursor: Option<String>,
    /// `lanes` only: live host capacity cooldowns; the quota owner defines
    /// their shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_cooldowns: Option<Vec<Value>>,
    /// `status` only: paths a writer may change unreviewed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_exempt: Option<Value>,
    /// Waits only: whether the awaited condition held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition_met: Option<bool>,
    /// Waits only: false when a silent provider ended the wait early.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// Waits only: why the wait ended without the condition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Waits only: already-settled lanes the wait ignored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored_settled: Option<u64>,
}

/// Schema of [`LaneList`].
pub fn lane_list_schema() -> Value {
    object(
        &[
            ("lanes", array(lane_row_schema())),
            ("next_cursor", nullable(string())),
        ],
        &[
            ("capacity_cooldowns", array(open_object())),
            ("review_exempt", any()),
            ("condition_met", boolean()),
            ("timed_out", boolean()),
            ("reason", string()),
            ("ignored_settled", unsigned()),
        ],
    )
}

/// The relay's `provider_seconds`: the record's whole milliseconds as fractional
/// seconds. The single definition of the conversion `fabric-runtime` applies
/// when it encodes an attempt, so the two cannot disagree.
pub fn provider_seconds(provider_ms: Option<u64>) -> Option<f64> {
    provider_ms.map(|millis| millis as f64 / 1000.0)
}

impl crate::run::CauseKind {
    pub const ALL: &'static [Self] = &[
        Self::SourceViewRefused,
        Self::ProjectBindingDirectoryUnsafe,
        Self::AccountLoginRequired,
        Self::RouteResolutionRefused,
        Self::AccessPolicyRefused,
        Self::DiskFloor,
        Self::DiskObservationUnavailable,
        Self::StoredPromptUnreadable,
        Self::CloudPlacementRemoved,
        Self::WriteGrantsRefused,
        Self::WorktreeBusy,
        Self::LaunchHandoffRefused,
        Self::PreparationRefused,
        Self::WriterPinMismatch {
            pinned: provenant_core::GitOid::Sha1([0; 20]),
            head: provenant_core::GitOid::Sha1([1; 20]),
        },
        Self::RetainedWriterImport,
        Self::UnsupportedPlatform,
        Self::UnknownPacingAccount,
        Self::UnregisteredAccount,
        Self::DeliveryPrepareCredentialHelper,
        Self::SpawnFailure,
        Self::ProcessCrash,
        Self::TokenBudget,
        Self::SettlementFailure,
        Self::ProviderEarlyStop,
        Self::ProviderStalled,
        Self::ProviderStalledRetry,
        Self::FreePoolQuota,
        Self::CommandUnavailable,
        Self::HostNativeUnconfigured,
        Self::IdentityMismatch,
        Self::ProviderCaptureDefect { line: 1 },
        Self::StoppedNoWork,
        Self::EmptyWriterResult,
        Self::ContextHandoff,
        Self::Blocked,
        Self::LaneTokenRefused,
        Self::LaneTokenLost,
        Self::ProviderTransportLost,
        Self::ProviderStoreFailed,
        Self::Steered,
        Self::Unrecorded,
    ];
}

#[cfg(test)]
mod terminal_cause_tests {
    use super::*;
    use crate::run::{AttemptState, CauseKind, Outcome};

    fn every_terminal_cause_is_covered(cause: CauseKind) {
        match cause {
            CauseKind::SourceViewRefused
            | CauseKind::ProjectBindingDirectoryUnsafe
            | CauseKind::AccountLoginRequired
            | CauseKind::RouteResolutionRefused
            | CauseKind::AccessPolicyRefused
            | CauseKind::DiskFloor
            | CauseKind::DiskObservationUnavailable
            | CauseKind::StoredPromptUnreadable
            | CauseKind::CloudPlacementRemoved
            | CauseKind::WriteGrantsRefused
            | CauseKind::WorktreeBusy
            | CauseKind::LaunchHandoffRefused
            | CauseKind::PreparationRefused
            | CauseKind::WriterPinMismatch { .. }
            | CauseKind::RetainedWriterImport
            | CauseKind::UnsupportedPlatform
            | CauseKind::UnknownPacingAccount
            | CauseKind::UnregisteredAccount
            | CauseKind::DeliveryPrepareCredentialHelper
            | CauseKind::SpawnFailure
            | CauseKind::ProcessCrash
            | CauseKind::TokenBudget
            | CauseKind::SettlementFailure
            | CauseKind::ProviderEarlyStop
            | CauseKind::ProviderStalled
            | CauseKind::ProviderStalledRetry
            | CauseKind::FreePoolQuota
            | CauseKind::CommandUnavailable
            | CauseKind::HostNativeUnconfigured
            | CauseKind::IdentityMismatch
            | CauseKind::ProviderCaptureDefect { .. }
            | CauseKind::StoppedNoWork
            | CauseKind::EmptyWriterResult
            | CauseKind::ContextHandoff
            | CauseKind::Blocked
            | CauseKind::LaneTokenRefused
            | CauseKind::LaneTokenLost
            | CauseKind::ProviderTransportLost
            | CauseKind::ProviderStoreFailed
            | CauseKind::Steered
            | CauseKind::Unrecorded => {}
        }
    }

    #[test]
    fn terminal_reasons_use_typed_causes_without_provider_text() {
        for cause in CauseKind::ALL.iter().copied() {
            every_terminal_cause_is_covered(cause);
            let state = AttemptState::Terminal {
                extra: Default::default(),
                cause: Some(cause),
                terminal_note: Some("fixture scoped note".into()),
                stop: None,
                outcome: Outcome::Failed,
                exit_code: Some(1),
                finished_at: provenant_core::WallTime::from_micros(1).unwrap(),
                reason: Some("secret provider text".into()),
            };
            let (_, reason) = LaneRow::state_and_reason(&state);
            let reason = reason.unwrap();
            if let CauseKind::ProviderCaptureDefect { line } = cause {
                assert!(
                    reason.contains(&format!("stdout.log line {line}")),
                    "{reason}"
                );
                assert!(reason.contains("fixture scoped note"));
            } else if let CauseKind::WriterPinMismatch { pinned, head } = cause {
                assert!(reason.contains(&pinned.to_string()), "{reason}");
                assert!(reason.contains(&head.to_string()), "{reason}");
                assert!(reason.contains("fixture scoped note"));
            } else {
                assert_eq!(reason, format!("{}; fixture scoped note", cause.detail()));
            }
            assert!(!reason.contains("secret"));
            let (_, label) = LaneRow::state_and_label(&state);
            assert_eq!(label.as_deref(), Some(cause.reason()));
            let label = label.unwrap();
            assert!(label.len() <= 60, "{cause:?}: {label}");
            assert!(!label.contains("fixture scoped note"), "{label}");
            assert!(!label.contains("secret"));
        }
        assert!(CauseKind::FreePoolQuota.detail().contains("paid route"));
    }

    #[test]
    fn a_rejection_without_a_recorded_cause_is_unrecorded() {
        let state = AttemptState::Terminal {
            extra: Default::default(),
            cause: None,
            terminal_note: None,
            stop: None,
            outcome: Outcome::Rejected,
            exit_code: None,
            finished_at: provenant_core::WallTime::from_micros(1).unwrap(),
            reason: None,
        };
        let (_, reason) = LaneRow::state_and_reason(&state);
        assert_eq!(reason.as_deref(), Some(CauseKind::Unrecorded.detail()));
        assert_ne!(
            reason.as_deref(),
            Some(CauseKind::AccessPolicyRefused.detail())
        );
        let (_, label) = LaneRow::state_and_label(&state);
        assert_eq!(label.as_deref(), Some(CauseKind::Unrecorded.reason()));
    }
}
