//! Evidence and facts for settlement of a lane attempt.
pub mod classify;
pub mod policy;
pub mod project;

use provenant_core::GitOid;
use serde::{Deserialize, Serialize};

use crate::declaration::{DeclarationCounts, DeclarationEvidence};
use crate::handoff::Handoff;
use crate::run::{
    CauseKind, CauseSource, DependantRelease, Outcome, SettlementClass, SettlementSignal,
    TerminalBasis,
};
use crate::settlement::policy::{AppliedPolicy, SettlementPolicy};
use crate::stop::Stop;

pub const SETTLEMENT_EVIDENCE_SCHEMA: u64 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SettlementEvidence {
    pub schema_version: u64,
    pub lane: LaneRole,
    pub host: HostFacts,
    pub handoff: DeclarationEvidence,
    /// Every declaration line, not just the one that settled the lane.
    #[serde(default)]
    pub declarations: DeclarationCounts,
    pub git: Option<GitEvidence>,
    pub custody: CustodyFacts,
    /// The effective policy, sealed so a re-drive reproduces the decision.
    #[serde(default)]
    pub policy: SettlementPolicy,
}

/// Where the settled handoff came from. The host synthesises one for budget
/// and context stops; otherwise the lane declared it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclarationSource {
    Declared,
    Host,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneRole {
    Reader,
    ModelWriter,
    AdapterWriter,
}

/// The holder's host phase result, before settlement classification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HostFacts {
    pub outcome: Outcome,
    pub cause: Option<CauseKind>,
    pub complete: bool,
    pub result_empty: bool,
    pub reason: Option<String>,
    pub terminal_note: Option<String>,
    pub signals: Vec<SettlementSignal>,
    pub denial: Option<String>,
    pub host_handoff: Option<Handoff>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CustodyFacts {
    pub launched: bool,
    pub cancelled: bool,
    pub steered: bool,
    pub cancellation_delivered: Option<bool>,
    pub import_cancelled: bool,
    pub process_exit: bool,
    pub stall: Option<CauseKind>,
    pub identity: IdentityEvidence,
    /// Run ended the provider with its done-exit stop (`declared_done`) after
    /// the lane declared done.
    #[serde(default)]
    pub done_exit: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct IdentityEvidence {
    pub conflict: bool,
    pub incomplete: IdentityPolicyEffect,
    pub eof_fragment_unsettles: bool,
    /// Whether the observed provider route matched the requested one. The
    /// host records `Observed` for an attempt that already failed, so a
    /// failure keeps its own cause. The classifier applies it in the identity
    /// step, so the class, the release and delivery eligibility follow the
    /// same decision.
    #[serde(default)]
    pub route: RouteIdentityFact,
}

/// The observed route against the resolved and applied routes, with the
/// identities a mismatch names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteIdentityFact {
    #[default]
    Observed,
    Unobserved,
    Mismatch {
        requested: String,
        observed: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdentityPolicyEffect {
    Complete,
    Proceed,
    Warn { message: String },
    Unsettle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GitEvidence {
    pub input_head: Option<GitOid>,
    pub writer_head: Option<GitOid>,
    pub uncommitted: Option<String>,
    /// The bounded, sorted paths behind the census note. Diagnostic only:
    /// the classifier keeps deciding from `uncommitted`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncommitted_paths: Vec<String>,
    /// The remote-tracking tip of the bound branch at the cut. Diagnostic
    /// only: `settle` never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_head: Option<GitOid>,
    pub primary: PrimaryCheckout,
    /// The lane's Git bypassed its private view, or the host cannot show it
    /// did not: the bound branch moved in the host repository while the
    /// view's head stayed at base or went unrecorded. A mandatory integrity
    /// fact, held for review under every settlement policy (#4170).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_view: Option<String>,
}
impl GitEvidence {
    pub fn head_progress(&self) -> HeadProgress {
        match (&self.input_head, &self.writer_head) {
            (Some(pinned), Some(head)) if pinned == head => HeadProgress::Unchanged,
            (Some(_), Some(_)) => HeadProgress::Moved,
            _ => HeadProgress::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrimaryCheckout {
    NotChecked,
    Clean,
    Warn { note: String },
    Review { note: String },
    Unavailable { note: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadProgress {
    Moved,
    Unchanged,
    Unknown,
}

/// A host stop that ended a provider after its lane completed: the stop's
/// signal or non-zero exit is not a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletedStop {
    /// Run's done-exit stop (`declared_done`) after a valid `done` declaration.
    DeclaredDone,
    /// The token-budget stop after a valid `done` declaration.
    TokenBudget,
}

/// How the sealed provider exit bears on an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedExit {
    /// Exit code zero, whether or not a stop was requested.
    Clean,
    /// An unclean exit after the host's own deadline, token-budget or context
    /// stop: the stop ended the provider, so the lane timed out.
    HostLimit,
    /// Any other signal, non-zero exit or missing process.
    Unclean,
}

/// The one exit rule for an outcome that stands. [`classify::settle_exited`]
/// decides by it; Run checks it again when it publishes a decision and whenever
/// it reads one back. A success or a review needs a clean provider exit, a host
/// stop that ended a completed lane, or a class whose rule settles as
/// succeeded. A writer-validation veto of a completed stop therefore still
/// publishes as review; an unexcused crash never does.
pub fn exit_supports(
    outcome: Outcome,
    clean_exit: bool,
    class: Option<SettlementClass>,
    completed_stop: Option<CompletedStop>,
) -> bool {
    !matches!(outcome, Outcome::Succeeded | Outcome::ReviewRequired)
        || clean_exit
        || completed_stop.is_some()
        || class.is_some_and(|class| {
            class.rule().terminal_outcome == crate::run::SettlementTerminalOutcome::Succeeded
        })
}

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OutcomeFact {
    pub outcome: Outcome,
    pub cause: Option<CauseKind>,
    pub settlement_class: SettlementClass,
    pub stop: Option<Stop>,
    pub cause_source: CauseSource,
    pub release: DependantRelease,
    pub terminal_basis: TerminalBasis,
    pub signals: Vec<SettlementSignal>,
    pub head_progress: Option<HeadProgress>,
    pub handoff: crate::handoff::HandoffResult,
    pub declaration_source: Option<DeclarationSource>,
    /// The host stop that ended this completed lane's provider, if any.
    pub completed_stop: Option<CompletedStop>,
    /// Declaration counts, absent for lanes that owe no handoff.
    pub declarations: Option<DeclarationCounts>,
    /// Non-default policy actions that changed the decision.
    pub applied: Vec<AppliedPolicy>,
    pub reason: Option<String>,
    pub terminal_note: Option<String>,
    pub complete: bool,
    pub delivery_eligible: bool,
}

impl SettlementEvidence {
    /// Evidence for a terminal the host decided without a lane result: a
    /// pre-launch refusal, a withdrawal, an owner stop after exit or a lost
    /// attempt. The lane owes no handoff and has no Git evidence, and
    /// `settle` still makes the decision.
    pub fn host_decided(host: HostFacts, custody: CustodyFacts) -> Self {
        Self {
            schema_version: SETTLEMENT_EVIDENCE_SCHEMA,
            lane: LaneRole::Reader,
            host,
            handoff: DeclarationEvidence::Missing,
            declarations: DeclarationCounts::default(),
            git: None,
            custody,
            policy: SettlementPolicy::shipped(),
        }
    }
}

impl HostFacts {
    /// A complete host decision with no result, signals or host handoff.
    pub fn decided(
        outcome: Outcome,
        cause: Option<CauseKind>,
        reason: Option<String>,
        terminal_note: Option<String>,
    ) -> Self {
        Self {
            outcome,
            cause,
            complete: true,
            result_empty: false,
            reason,
            terminal_note,
            signals: Vec::new(),
            denial: None,
            host_handoff: None,
        }
    }
}

impl CustodyFacts {
    /// Custody of an attempt the host decided: no stall, steer, import or
    /// process exit, and a complete identity with no route to compare.
    pub fn host_decided(launched: bool, cancelled: bool) -> Self {
        Self {
            launched,
            cancelled,
            steered: false,
            cancellation_delivered: None,
            import_cancelled: false,
            process_exit: false,
            stall: None,
            identity: IdentityEvidence {
                conflict: false,
                incomplete: IdentityPolicyEffect::Complete,
                eof_fragment_unsettles: false,
                route: RouteIdentityFact::Observed,
            },
            done_exit: false,
        }
    }
}

#[cfg(any(test, feature = "fixture"))]
impl SettlementEvidence {
    /// A launched, complete fixture with no declaration or Git evidence.
    pub fn fixture(lane: LaneRole, outcome: Outcome, cause: Option<CauseKind>) -> Self {
        let reason =
            matches!(outcome, Outcome::Unsettled | Outcome::Lost).then(|| "fixture".into());
        Self {
            lane,
            ..Self::host_decided(
                HostFacts::decided(outcome, cause, reason, None),
                CustodyFacts {
                    cancellation_delivered: Some(true),
                    process_exit: true,
                    ..CustodyFacts::host_decided(true, outcome == Outcome::Cancelled)
                },
            )
        }
    }
}
