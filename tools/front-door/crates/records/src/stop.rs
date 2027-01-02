//! The format-2 stop: one typed cause and the writer's handoff, sealed at
//! settlement, and the one table of what follows each cause.
//!
//! [`STOP_TABLE`] owns the default next step of every cause and how many
//! fresh same-route attempts precede it. The override point is the graph
//! node's `on_stop` entry for a cause ([`OnStop`]), applied by
//! [`StopCause::next_step`]; a pinned cause ignores it, and a stop whose
//! custody is not proved released always goes to the chair. Route
//! availability and the continuation budget are applied after this, by the
//! graph runtime's one decision function. They can turn a step into
//! [`NextStep::Chair`], with one exception: a stop that
//! [`StopCause::continues_on_same_route`] and finds no different route for its
//! new-route step continues on its own route in a fresh session, while each
//! round adds a commit or changes the handoff's `remaining[]`.
//! `docs/specs/run.md#what-follows-a-stop` mirrors the table and a test keeps
//! the two equal.
use crate::handoff::{HANDOFF_BYTES, Handoff, HandoffResult, HandoffStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Why an attempt ended without finishing its brief. A finished attempt seals
/// no stop. Each cause is one fact; facts about the worktree, such as whether
/// it holds a new commit, live beside the stop, not in its cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    // Declared by the writer or read from its final answer.
    /// The handoff says `stopped_early`: work remains and the writer could
    /// not finish it in this attempt.
    StoppedEarly,
    /// A declared stop with no work to show for it: the launch-pinned head did
    /// not move. No-work is a fact on the outcome, not a stop the writer
    /// declared, so the sealed stop keeps the handoff's `stopped_early` cause;
    /// the graph projects no-work from the fact cause instead.
    StoppedNoWork,
    /// The handoff says `blocked` and names an owner decision or a missing
    /// capability in `blocked_on`, or names no kind. The stop carries the
    /// handoff, so its note names what blocks it.
    Blocked,
    /// The handoff says `blocked` with `blocked_on: environment`: a tool,
    /// lock, build, hook, disk or network problem the writer could not clear.
    BlockedEnvironment,
    /// The handoff says `blocked` with `blocked_on: dependency`: the writer
    /// waits on another lane, CI or a merge.
    BlockedDependency,
    /// A writer on a model route ended without a final handoff.
    HandoffMissing,
    /// The final handoff was present but could not be decoded or validated.
    HandoffMalformed,
    /// The provider ended with an empty final message.
    EmptyResult,
    /// A writer left edits it did not commit.
    Uncommitted,
    /// The lane asked for input; the question waits in the lane handoff.
    InputRequired,

    // The host stopped a running writer.
    /// The writer reached `lanes.context_handoff_tokens`; a fresh attempt
    /// continues from its handoff on the same worktree.
    ContextHandoff,
    /// The writer reached its token budget.
    TokenBudget,
    /// The attempt reached its runtime deadline.
    Deadline,
    /// The owner or the chair cancelled the attempt.
    Cancelled,

    // The provider ended the attempt.
    /// The provider reported a stop other than a finished turn.
    ProviderStop,
    ProcessCrash,
    AuthRequired,
    /// A rate, quota or free-pool limit.
    UsageLimited,
    ModelUnavailable,
    AdapterUnavailable,
    PermissionDenied,
    IdentityMismatch,
    /// The lane's launch-time access token was refused at start before doing
    /// any work. It re-reads the account's current token and starts once more
    /// with the same configuration (reader or writer, pinned or not), then goes
    /// to the chair if refused again.
    LaneTokenRefused,
    /// The lane's launch-time access token was revoked or expired mid-run
    /// while the account login stayed usable. A writer continues from its
    /// handoff on a new token; the successor's launch re-probes the account.
    LaneTokenLost,
    /// An unknown provider error that does not match rate/quota, auth or model unavailability.
    /// Retried once without marking the account exhausted, then falls back across eligible routes.
    Unclassified,
    /// The connection to the provider's service dropped mid-run (a reset or a
    /// closed socket). Transient and the provider's own: it takes one fresh
    /// attempt on the same route, then another route.
    ProviderTransport,
    /// The provider's own local store failed (a database statement or a full
    /// disk). A host fault: the same route would fail the same way, so it goes
    /// to the chair and is never retried on the route.
    ProviderStoreFailed,

    // The host refused before the provider started.
    SourceViewRefused,
    RouteRefused,
    AccessPolicyRefused,
    DiskFloor,
    DiskUnobserved,
    PromptUnreadable,
    /// The attempt asked for cloud placement, which was removed; cloud
    /// sessions launch with `provenant cloud launch`.
    CloudPlacementRemoved,
    WriteGrantsRefused,
    WorktreeBusy,
    LaunchHandoffRefused,
    /// A local preparation step refused the launch before custody. The attempt
    /// names the step and carries its reason and remedy, so this is not a lost
    /// or refused handoff to a guardian.
    PreparationRefused,
    RetainedWriterImport,
    UnsupportedPlatform,
    UnknownPacingAccount,
    UnregisteredAccount,
    CredentialHelperFailed,
    CommandUnavailable,
    HostNativeUnconfigured,
    SpawnFailure,

    // Settlement could not establish the attempt's end.
    SettlementFailed,
    Lost,
    Unsettled,
    Quarantined,
    /// The host interrupted the attempt to deliver a queued steering turn.
    Steered,
}

/// How the next attempt starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Continuation {
    /// Continue the provider session of the stopped attempt.
    Resume,
    /// Start a new session on the same worktree, briefed with the handoff.
    Fresh,
}

/// What follows a stop. A session never crosses routes, so a new route is
/// always a fresh continuation; the chair is not a continuation at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum NextStep {
    /// Another attempt on the route that stopped.
    SameRoute { continuation: Continuation },
    /// Another attempt on a different route: another declared route, or a
    /// redraw of the alias pool without the routes that stopped.
    NewRoute,
    /// No automatic attempt. The graph pauses for the chair.
    Chair,
}

impl NextStep {
    pub const fn continuation(self) -> Option<Continuation> {
        match self {
            Self::SameRoute { continuation } => Some(continuation),
            Self::NewRoute => Some(Continuation::Fresh),
            Self::Chair => None,
        }
    }
}

/// Facts the table reads beside the cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StopFacts {
    /// Same-route retries already taken after stops with this cause.
    pub retries: u8,
    /// No process of the stopped attempt can still write: settlement proved
    /// its custody released. The default, `false`, sends every stop to the
    /// chair.
    pub custody_released: bool,
}

/// A graph node's `on_stop` policy: the step to take for a cause instead of
/// its default. A value is a step object (`{"step": "same_route",
/// "continuation": "fresh"}`) or its name (`"same_route"` is fresh).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OnStop(#[serde(deserialize_with = "on_stop_steps")] BTreeMap<StopCause, NextStep>);

impl OnStop {
    pub fn new(steps: BTreeMap<StopCause, NextStep>) -> Self {
        Self(steps)
    }

    pub fn get(&self, cause: StopCause) -> Option<NextStep> {
        self.0.get(&cause).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (StopCause, NextStep)> + '_ {
        self.0.iter().map(|(cause, step)| (*cause, *step))
    }
}

fn on_stop_steps<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<StopCause, NextStep>, D::Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Named {
        SameRoute,
        NewRoute,
        Chair,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Named(Named),
        Step(NextStep),
    }
    let wire = BTreeMap::<StopCause, Wire>::deserialize(deserializer)?;
    Ok(wire
        .into_iter()
        .map(|(cause, step)| {
            let step = match step {
                Wire::Named(Named::SameRoute) => NextStep::SameRoute {
                    continuation: Continuation::Fresh,
                },
                Wire::Named(Named::NewRoute) => NextStep::NewRoute,
                Wire::Named(Named::Chair) => NextStep::Chair,
                Wire::Step(step) => step,
            };
            (cause, step)
        })
        .collect())
}

/// One row of [`STOP_TABLE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopRule {
    pub cause: StopCause,
    pub source: crate::run::CauseSource,
    pub default: NextStep,
    /// A pinned cause always takes its default; `on_stop` cannot move it.
    pub pinned: bool,
    /// Same-route retries before the default applies. A transient cause takes
    /// one.
    pub retries: u8,
    /// How a bounded same-route retry resumes. Most causes start fresh;
    /// provider transport retries the session that was interrupted.
    pub retry_continuation: Continuation,
    /// The advance code a stop reports when no route takes it over. Derived
    /// from the sealed cause, never re-projected from the provider outcome.
    pub advance_code: &'static str,
}

const NEW: NextStep = NextStep::NewRoute;
const CHAIR: NextStep = NextStep::Chair;

/// The one table from a sealed cause to its advance code. A lost lane token is
/// a token problem, not an authentication failure: it keeps its own code.
/// Exhaustive, so a new cause must name its code here.
const fn default_advance_code(cause: StopCause) -> &'static str {
    use StopCause::*;
    match cause {
        AuthRequired => "auth_required",
        UsageLimited => "usage_limited",
        ModelUnavailable => "model_unavailable",
        AdapterUnavailable => "adapter_unavailable",
        Unclassified => "unclassified",
        SpawnFailure => "spawn_failure",
        LaneTokenRefused => "lane_token_refused",
        LaneTokenLost => "lane_token_lost",
        StoppedEarly => "stopped_early",
        ContextHandoff => "context_handoff",
        other => other.as_str(),
    }
}

const fn rule(cause: StopCause, default: NextStep, source: crate::run::CauseSource) -> StopRule {
    StopRule {
        cause,
        source,
        default,
        pinned: false,
        retries: 0,
        retry_continuation: Continuation::Fresh,
        advance_code: default_advance_code(cause),
    }
}

/// A transient cause: one fresh attempt on the same route, then `default`.
const fn once(cause: StopCause, default: NextStep, source: crate::run::CauseSource) -> StopRule {
    StopRule {
        cause,
        source,
        default,
        pinned: false,
        retries: 1,
        retry_continuation: Continuation::Fresh,
        advance_code: default_advance_code(cause),
    }
}

/// A transient cause that retries the same provider session once.
const fn once_resume(
    cause: StopCause,
    default: NextStep,
    source: crate::run::CauseSource,
) -> StopRule {
    StopRule {
        cause,
        source,
        default,
        pinned: false,
        retries: 1,
        retry_continuation: Continuation::Resume,
        advance_code: default_advance_code(cause),
    }
}

const fn pinned(cause: StopCause, source: crate::run::CauseSource) -> StopRule {
    StopRule {
        cause,
        source,
        default: CHAIR,
        pinned: true,
        retries: 0,
        retry_continuation: Continuation::Fresh,
        advance_code: default_advance_code(cause),
    }
}

/// The one table of what follows a stop: exactly one row per cause.
pub const STOP_TABLE: &[StopRule] = {
    use StopCause::*;
    &[
        rule(StoppedEarly, NEW, crate::run::CauseSource::Provider),
        rule(StoppedNoWork, NEW, crate::run::CauseSource::Provider),
        pinned(Blocked, crate::run::CauseSource::Owner),
        once(BlockedEnvironment, CHAIR, crate::run::CauseSource::Provider),
        rule(BlockedDependency, CHAIR, crate::run::CauseSource::Provider),
        rule(HandoffMissing, CHAIR, crate::run::CauseSource::Provider),
        once(EmptyResult, NEW, crate::run::CauseSource::Provider),
        rule(Uncommitted, CHAIR, crate::run::CauseSource::Provider),
        pinned(InputRequired, crate::run::CauseSource::Owner),
        rule(ContextHandoff, NEW, crate::run::CauseSource::Host),
        rule(TokenBudget, CHAIR, crate::run::CauseSource::Host),
        rule(Deadline, CHAIR, crate::run::CauseSource::Host),
        pinned(Cancelled, crate::run::CauseSource::Owner),
        once(ProviderStop, NEW, crate::run::CauseSource::Provider),
        once(ProcessCrash, NEW, crate::run::CauseSource::Host),
        rule(AuthRequired, NEW, crate::run::CauseSource::Provider),
        rule(UsageLimited, NEW, crate::run::CauseSource::Provider),
        rule(ModelUnavailable, NEW, crate::run::CauseSource::Provider),
        rule(AdapterUnavailable, NEW, crate::run::CauseSource::Host),
        rule(PermissionDenied, CHAIR, crate::run::CauseSource::Host),
        pinned(IdentityMismatch, crate::run::CauseSource::Host),
        once(LaneTokenRefused, CHAIR, crate::run::CauseSource::Host),
        rule(LaneTokenLost, NEW, crate::run::CauseSource::Host),
        rule(SourceViewRefused, CHAIR, crate::run::CauseSource::Host),
        rule(RouteRefused, CHAIR, crate::run::CauseSource::Host),
        rule(AccessPolicyRefused, CHAIR, crate::run::CauseSource::Owner),
        rule(DiskFloor, CHAIR, crate::run::CauseSource::Host),
        once(DiskUnobserved, NEW, crate::run::CauseSource::Host),
        rule(PromptUnreadable, CHAIR, crate::run::CauseSource::Host),
        rule(CloudPlacementRemoved, CHAIR, crate::run::CauseSource::Owner),
        rule(WriteGrantsRefused, CHAIR, crate::run::CauseSource::Owner),
        rule(WorktreeBusy, CHAIR, crate::run::CauseSource::Host),
        rule(LaunchHandoffRefused, CHAIR, crate::run::CauseSource::Host),
        rule(PreparationRefused, CHAIR, crate::run::CauseSource::Host),
        rule(RetainedWriterImport, CHAIR, crate::run::CauseSource::Host),
        rule(UnsupportedPlatform, CHAIR, crate::run::CauseSource::Host),
        rule(UnknownPacingAccount, CHAIR, crate::run::CauseSource::Host),
        rule(UnregisteredAccount, CHAIR, crate::run::CauseSource::Host),
        rule(CredentialHelperFailed, CHAIR, crate::run::CauseSource::Host),
        rule(CommandUnavailable, CHAIR, crate::run::CauseSource::Host),
        rule(HostNativeUnconfigured, CHAIR, crate::run::CauseSource::Host),
        once(SpawnFailure, NEW, crate::run::CauseSource::Host),
        rule(SettlementFailed, CHAIR, crate::run::CauseSource::Host),
        rule(Lost, CHAIR, crate::run::CauseSource::Host),
        rule(Unsettled, CHAIR, crate::run::CauseSource::Host),
        rule(Quarantined, CHAIR, crate::run::CauseSource::Host),
        rule(HandoffMalformed, CHAIR, crate::run::CauseSource::Provider),
        pinned(Steered, crate::run::CauseSource::Host),
        once(Unclassified, NEW, crate::run::CauseSource::Provider),
        once_resume(ProviderTransport, NEW, crate::run::CauseSource::Provider),
        rule(ProviderStoreFailed, CHAIR, crate::run::CauseSource::Host),
    ]
};

impl StopCause {
    /// Every cause. `ordinal` matches exhaustively, so a new variant fails to
    /// compile there, and the assertion below keeps this list in step.
    pub const ALL: [StopCause; 51] = {
        use StopCause::*;
        [
            StoppedEarly,
            Blocked,
            BlockedEnvironment,
            BlockedDependency,
            HandoffMissing,
            EmptyResult,
            Uncommitted,
            InputRequired,
            ContextHandoff,
            TokenBudget,
            Deadline,
            Cancelled,
            ProviderStop,
            ProcessCrash,
            AuthRequired,
            UsageLimited,
            ModelUnavailable,
            AdapterUnavailable,
            PermissionDenied,
            IdentityMismatch,
            LaneTokenLost,
            SourceViewRefused,
            RouteRefused,
            AccessPolicyRefused,
            DiskFloor,
            DiskUnobserved,
            PromptUnreadable,
            CloudPlacementRemoved,
            WriteGrantsRefused,
            WorktreeBusy,
            LaunchHandoffRefused,
            RetainedWriterImport,
            UnsupportedPlatform,
            UnknownPacingAccount,
            UnregisteredAccount,
            CredentialHelperFailed,
            CommandUnavailable,
            HostNativeUnconfigured,
            SpawnFailure,
            SettlementFailed,
            Lost,
            Unsettled,
            Quarantined,
            HandoffMalformed,
            Steered,
            Unclassified,
            PreparationRefused,
            StoppedNoWork,
            ProviderTransport,
            ProviderStoreFailed,
            LaneTokenRefused,
        ]
    };

    const fn ordinal(self) -> usize {
        use StopCause::*;
        match self {
            StoppedEarly => 0,
            Blocked => 1,
            BlockedEnvironment => 2,
            BlockedDependency => 3,
            HandoffMissing => 4,
            EmptyResult => 5,
            Uncommitted => 6,
            InputRequired => 7,
            ContextHandoff => 8,
            TokenBudget => 9,
            Deadline => 10,
            Cancelled => 11,
            ProviderStop => 12,
            ProcessCrash => 13,
            AuthRequired => 14,
            UsageLimited => 15,
            ModelUnavailable => 16,
            AdapterUnavailable => 17,
            PermissionDenied => 18,
            IdentityMismatch => 19,
            LaneTokenLost => 20,
            SourceViewRefused => 21,
            RouteRefused => 22,
            AccessPolicyRefused => 23,
            DiskFloor => 24,
            DiskUnobserved => 25,
            PromptUnreadable => 26,
            CloudPlacementRemoved => 27,
            WriteGrantsRefused => 28,
            WorktreeBusy => 29,
            LaunchHandoffRefused => 30,
            RetainedWriterImport => 31,
            UnsupportedPlatform => 32,
            UnknownPacingAccount => 33,
            UnregisteredAccount => 34,
            CredentialHelperFailed => 35,
            CommandUnavailable => 36,
            HostNativeUnconfigured => 37,
            SpawnFailure => 38,
            SettlementFailed => 39,
            Lost => 40,
            Unsettled => 41,
            Quarantined => 42,
            HandoffMalformed => 43,
            Steered => 44,
            Unclassified => 45,
            PreparationRefused => 46,
            StoppedNoWork => 47,
            ProviderTransport => 48,
            ProviderStoreFailed => 49,
            LaneTokenRefused => 50,
        }
    }

    /// The declaration is complete; the invariant test covers every cause.
    #[allow(clippy::expect_used)] // Compiled table; completeness is a tested invariant.
    pub fn rule(self) -> StopRule {
        STOP_TABLE
            .iter()
            .copied()
            .find(|rule| rule.cause == self)
            .expect("every stop cause has one declared rule")
    }

    pub fn source(self) -> crate::run::CauseSource {
        self.rule().source
    }

    pub fn default_next(self) -> NextStep {
        self.rule().default
    }

    /// The advance code this cause reports when no route can take it over.
    /// Every graph reader uses this one table, so a cause can never be
    /// reported under a different name than the one it sealed.
    pub fn advance_code(self) -> &'static str {
        self.rule().advance_code
    }

    /// What follows a stop with this cause: the chair while custody is not
    /// proved released (an unresolved attempt retains its custody), the chair
    /// once `lane_token_refused` has spent its single retry even under an
    /// `on_stop` override, else the node's `on_stop` override unless the cause
    /// is pinned, else a fresh same-route attempt while the cause's retries
    /// last, else the default.
    pub fn next_step(self, on_stop: &OnStop, facts: StopFacts) -> NextStep {
        if !facts.custody_released {
            return CHAIR;
        }
        let rule = self.rule();
        if self == Self::LaneTokenRefused && facts.retries >= rule.retries {
            return CHAIR;
        }
        match on_stop.get(self) {
            Some(step) if !rule.pinned => step,
            _ if facts.retries < rule.retries => NextStep::SameRoute {
                continuation: rule.retry_continuation,
            },
            _ => rule.default,
        }
    }

    /// A stop the work can recover from on its own route: the writer stopped
    /// early (with or without work to show for it), or the host ended the
    /// attempt on a lost lane token or a context handoff. With no different
    /// route to take, such a stop continues on the same route in a fresh
    /// session rather than pausing the graph.
    pub const fn continues_on_same_route(self) -> bool {
        matches!(
            self,
            Self::StoppedEarly | Self::StoppedNoWork | Self::LaneTokenLost | Self::ContextHandoff
        )
    }

    /// A usage limit, an unavailable model or a missing login: the route
    /// cannot serve the work now, so it moves to another agent at once.
    pub const fn depleted(self) -> bool {
        matches!(
            self,
            Self::UsageLimited | Self::ModelUnavailable | Self::AuthRequired
        )
    }

    /// The cause a terminal outcome names by itself, for an attempt that
    /// sealed no more specific stop. A failed task is not a stop.
    pub const fn of_outcome(outcome: crate::run::Outcome) -> Option<Self> {
        use crate::run::Outcome as O;
        match outcome {
            O::Succeeded | O::ReviewRequired | O::Failed | O::Rejected => None,
            O::Cancelled => Some(Self::Cancelled),
            O::TimedOut => Some(Self::Deadline),
            O::RateLimited | O::QuotaLimited => Some(Self::UsageLimited),
            O::AuthRequired => Some(Self::AuthRequired),
            O::ModelUnavailable => Some(Self::ModelUnavailable),
            O::PermissionDenied => Some(Self::PermissionDenied),
            O::Quarantined => Some(Self::Quarantined),
            O::Lost => Some(Self::Lost),
            O::Unsettled => Some(Self::Unsettled),
            O::Uncommitted => Some(Self::Uncommitted),
            O::InputRequired => Some(Self::InputRequired),
            O::Unclassified => Some(Self::Unclassified),
        }
    }

    /// The cause a handoff status declares, when it declares unfinished work.
    /// A blocked status declares [`StopCause::Blocked`]; the handoff's
    /// `blocked_on` may refine it, see [`StopCause::declared_by`].
    pub const fn declared(status: HandoffStatus) -> Option<Self> {
        match status {
            HandoffStatus::Done => None,
            HandoffStatus::StoppedEarly => Some(Self::StoppedEarly),
            HandoffStatus::Blocked => Some(Self::Blocked),
        }
    }

    /// The cause a handoff declares, with a blocked handoff's `blocked_on`
    /// choosing among the blocked causes.
    pub fn declared_by(handoff: &Handoff) -> Option<Self> {
        Self::declared(handoff.status).map(|cause| cause.refined_by(Some(handoff)))
    }

    /// A `blocked` cause refined by the `blocked_on` its handoff names: an
    /// environment or dependency block takes its own cause, any other kind or
    /// none keeps `blocked`. Every other cause is unchanged.
    pub fn refined_by(self, handoff: Option<&Handoff>) -> Self {
        use crate::handoff::BlockedOn;
        match (self, handoff.and_then(Handoff::blocked_on)) {
            (Self::Blocked, Some(BlockedOn::Environment)) => Self::BlockedEnvironment,
            (Self::Blocked, Some(BlockedOn::Dependency)) => Self::BlockedDependency,
            _ => self,
        }
    }

    /// The cause a handoff must declare for this cause to be sealed with it:
    /// a declared stop needs the handoff that declared it. Each blocked cause
    /// needs a `blocked` handoff.
    const fn required_declaration(self) -> Option<Self> {
        match self {
            Self::StoppedEarly => Some(Self::StoppedEarly),
            Self::Blocked | Self::BlockedEnvironment | Self::BlockedDependency => {
                Some(Self::Blocked)
            }
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        use StopCause::*;
        match self {
            StoppedEarly => "stopped_early",
            StoppedNoWork => "stopped_no_work",
            Blocked => "blocked",
            BlockedEnvironment => "blocked_environment",
            BlockedDependency => "blocked_dependency",
            HandoffMissing => "handoff_missing",
            HandoffMalformed => "handoff_malformed",
            EmptyResult => "empty_result",
            Uncommitted => "uncommitted",
            InputRequired => "input_required",
            ContextHandoff => "context_handoff",
            TokenBudget => "token_budget",
            Deadline => "deadline",
            Cancelled => "cancelled",
            ProviderStop => "provider_stop",
            ProcessCrash => "process_crash",
            AuthRequired => "auth_required",
            UsageLimited => "usage_limited",
            ModelUnavailable => "model_unavailable",
            AdapterUnavailable => "adapter_unavailable",
            PermissionDenied => "permission_denied",
            IdentityMismatch => "identity_mismatch",
            LaneTokenRefused => "lane_token_refused",
            LaneTokenLost => "lane_token_lost",
            SourceViewRefused => "source_view_refused",
            RouteRefused => "route_refused",
            AccessPolicyRefused => "access_policy_refused",
            DiskFloor => "disk_floor",
            DiskUnobserved => "disk_unobserved",
            PromptUnreadable => "prompt_unreadable",
            CloudPlacementRemoved => "cloud_placement_removed",
            WriteGrantsRefused => "write_grants_refused",
            WorktreeBusy => "worktree_busy",
            LaunchHandoffRefused => "launch_handoff_refused",
            PreparationRefused => "preparation_refused",
            RetainedWriterImport => "retained_writer_import",
            UnsupportedPlatform => "unsupported_platform",
            UnknownPacingAccount => "unknown_pacing_account",
            UnregisteredAccount => "unregistered_account",
            CredentialHelperFailed => "credential_helper_failed",
            CommandUnavailable => "command_unavailable",
            HostNativeUnconfigured => "host_native_unconfigured",
            SpawnFailure => "spawn_failure",
            SettlementFailed => "settlement_failed",
            Lost => "lost",
            Unsettled => "unsettled",
            Quarantined => "quarantined",
            Steered => "steered",
            Unclassified => "unclassified",
            ProviderTransport => "provider_transport",
            ProviderStoreFailed => "provider_store_failed",
        }
    }
}

const _: () = {
    let mut i = 0;
    while i < StopCause::ALL.len() {
        assert!(StopCause::ALL[i].ordinal() == i);
        i += 1;
    }
};

/// The stop cause of a terminal cause. Exhaustive, so a new terminal cause
/// must name its stop cause. A host refusal without a more specific cause has
/// no entry: preparation names the cause that refused.
impl From<crate::run::CauseKind> for StopCause {
    fn from(cause: crate::run::CauseKind) -> Self {
        use crate::run::CauseKind as T;
        match cause {
            T::SourceViewRefused => Self::SourceViewRefused,
            T::ProjectBindingDirectoryUnsafe => Self::AccessPolicyRefused,
            T::AccountLoginRequired => Self::AuthRequired,
            T::RouteResolutionRefused => Self::RouteRefused,
            T::AccessPolicyRefused => Self::AccessPolicyRefused,
            T::DiskFloor => Self::DiskFloor,
            T::DiskObservationUnavailable => Self::DiskUnobserved,
            T::StoredPromptUnreadable => Self::PromptUnreadable,
            T::CloudPlacementRemoved => Self::CloudPlacementRemoved,
            T::WriteGrantsRefused => Self::WriteGrantsRefused,
            T::WorktreeBusy => Self::WorktreeBusy,
            T::LaunchHandoffRefused => Self::LaunchHandoffRefused,
            T::PreparationRefused => Self::PreparationRefused,
            T::WriterPinMismatch { .. } => Self::LaunchHandoffRefused,
            T::RetainedWriterImport => Self::RetainedWriterImport,
            T::UnsupportedPlatform => Self::UnsupportedPlatform,
            T::UnknownPacingAccount => Self::UnknownPacingAccount,
            T::UnregisteredAccount => Self::UnregisteredAccount,
            T::DeliveryPrepareCredentialHelper => Self::CredentialHelperFailed,
            T::SpawnFailure => Self::SpawnFailure,
            T::ProcessCrash => Self::ProcessCrash,
            T::TokenBudget => Self::TokenBudget,
            T::SettlementFailure => Self::SettlementFailed,
            T::ProviderEarlyStop => Self::ProviderStop,
            T::ProviderStalled => Self::ProviderStop,
            T::ProviderStalledRetry => Self::ProviderStop,
            T::FreePoolQuota => Self::UsageLimited,
            T::CommandUnavailable => Self::CommandUnavailable,
            T::HostNativeUnconfigured => Self::HostNativeUnconfigured,
            T::IdentityMismatch => Self::IdentityMismatch,
            T::ProviderCaptureDefect { .. } => Self::Unsettled,
            T::StoppedNoWork => Self::StoppedNoWork,
            T::EmptyWriterResult => Self::EmptyResult,
            T::ContextHandoff => Self::ContextHandoff,
            T::Blocked => Self::Blocked,
            T::LaneTokenRefused => Self::LaneTokenRefused,
            T::LaneTokenLost => Self::LaneTokenLost,
            T::ProviderTransportLost => Self::ProviderTransport,
            T::ProviderStoreFailed => Self::ProviderStoreFailed,
            T::Steered => Self::Steered,
            T::Unrecorded => Self::Unsettled,
        }
    }
}

impl std::fmt::Display for StopCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A sealed stop. The handoff is decoded once, at settlement, and stored
/// typed; nothing re-reads it from result text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StopWire")]
pub struct Stop {
    cause: StopCause,
    // Boxed: a handoff is large, and a stop rides inside every terminal state.
    handoff: Box<HandoffResult>,
    #[serde(flatten)]
    extra: crate::ExtraFields,
}

#[derive(Deserialize)]
struct StopWire {
    cause: StopCause,
    handoff: HandoffResult,
    #[serde(flatten)]
    extra: crate::ExtraFields,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StopError {
    #[error("{0}")]
    Handoff(&'static str),
    #[error("handoff exceeds 12288 bytes")]
    HandoffBytes,
    #[error("a {0} stop needs a handoff with status {0}")]
    Declared(StopCause),
}

impl Stop {
    /// A declared cause (`stopped_early`, `blocked`) needs the handoff that
    /// declared it. Any other cause may carry the writer's last handoff.
    pub fn new(cause: StopCause, handoff: Option<Handoff>) -> Result<Self, StopError> {
        Self::with_extra(cause, Ok(handoff), Default::default())
    }

    fn with_extra(
        cause: StopCause,
        handoff: HandoffResult,
        extra: crate::ExtraFields,
    ) -> Result<Self, StopError> {
        if let Ok(Some(handoff)) = &handoff {
            handoff.validate().map_err(StopError::Handoff)?;
            let bytes = serde_json::to_vec(handoff).map_err(|_| StopError::HandoffBytes)?;
            if bytes.len() > HANDOFF_BYTES {
                return Err(StopError::HandoffBytes);
            }
        }
        let declared = handoff
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|handoff| StopCause::declared(handoff.status));
        if let Some(required) = cause.required_declaration()
            && declared != Some(required)
        {
            return Err(StopError::Declared(required));
        }
        Ok(Self {
            cause,
            handoff: Box::new(handoff),
            extra,
        })
    }

    /// The stop a handoff declares: none for a `done` handoff, an error for
    /// one that cannot be sealed.
    pub fn declared(handoff: Handoff) -> Result<Option<Self>, StopError> {
        let Some(cause) = StopCause::declared_by(&handoff) else {
            return Ok(None);
        };
        Self::new(cause, Some(handoff)).map(Some)
    }

    /// The stop settlement seals: the recorded terminal cause if any, else the
    /// cause the host outcome names, else the cause the handoff declares, else
    /// none (a finished attempt). Host facts such as lost or unsettled custody
    /// outrank the writer's account. `uncommitted` is not such a fact: it says
    /// how the work was left, and a declared stop already covers edits left on
    /// the worktree, so the declared cause wins over it.
    pub fn sealed(
        cause: Option<crate::run::CauseKind>,
        outcome: crate::run::Outcome,
        reason: crate::run::SettlementClass,
        handoff: HandoffResult,
    ) -> Result<Option<Self>, StopError> {
        let declared = handoff
            .as_ref()
            .is_ok_and(|handoff| handoff.as_ref().is_some_and(Handoff::unfinished));
        let host = if reason == crate::run::SettlementClass::HandoffMalformed {
            Some(StopCause::HandoffMalformed)
        } else {
            cause
                // `stopped_no_work` is a fact about the launch-pinned head,
                // not a cause the writer declared. Keep it on the outcome
                // fact; the sealed stop keeps the handoff's declared cause
                // (`stopped_early`) so the two agree on the stop itself.
                .filter(|cause| *cause != crate::run::CauseKind::StoppedNoWork)
                .map(Into::into)
                .or(reason.rule().stop_cause)
        }
        .or_else(|| {
            StopCause::of_outcome(outcome)
                .filter(|cause| !(declared && *cause == StopCause::Uncommitted))
        })
        .map(|cause| cause.refined_by(handoff.as_ref().ok().and_then(Option::as_ref)));
        match (host, handoff) {
            (Some(cause), handoff) => {
                Self::with_extra(cause, handoff, Default::default()).map(Some)
            }
            (None, Ok(Some(handoff))) => Self::declared(handoff),
            (None, Ok(None)) => Ok(None),
            (None, Err(error)) => {
                Self::with_extra(StopCause::HandoffMalformed, Err(error), Default::default())
                    .map(Some)
            }
        }
    }

    pub fn cause(&self) -> StopCause {
        self.cause
    }

    pub fn handoff(&self) -> Option<&Handoff> {
        (*self.handoff).as_ref().ok().and_then(Option::as_ref)
    }

    pub fn handoff_result(&self) -> &HandoffResult {
        &self.handoff
    }

    /// Derive a view with a new handoff while preserving the cause and extensions.
    /// The retained stop is untouched and the usual sealed-stop checks still apply.
    pub fn with_handoff(&self, handoff: HandoffResult) -> Result<Self, StopError> {
        Self::with_extra(self.cause, handoff, self.extra.clone())
    }

    /// The writer's own one-line account, such as what blocks a `blocked`
    /// stop, for `status` and `output`.
    pub fn note(&self) -> Option<&str> {
        match &*self.handoff {
            Ok(handoff) => handoff.as_ref().map(|handoff| handoff.note.as_str()),
            Err(error) => error
                .retained
                .get("note")
                .and_then(serde_json::Value::as_str),
        }
    }

    pub fn next_step(&self, on_stop: &OnStop, facts: StopFacts) -> NextStep {
        self.cause.next_step(on_stop, facts)
    }
}

impl TryFrom<StopWire> for Stop {
    type Error = StopError;

    fn try_from(wire: StopWire) -> Result<Self, Self::Error> {
        Self::with_extra(wire.cause, wire.handoff, wire.extra)
    }
}
