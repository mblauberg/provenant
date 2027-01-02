//! Format-2 records: the stop table and the canonical encoding of each record.
use crate::handoff::{Handoff, HandoffStatus};
use crate::{
    CanonicalV1, Continuation, FindingDecision, FindingDisposition, Layer, Limit, LimitStrength,
    Limits, NextStep, OnStop, Pause, PauseCause, STOP_TABLE, Stop, StopCause, StopFacts, WorkKey,
    decode,
};
use provenant_core::{GitOid, ProjectId};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[test]
fn each_stop_cause_round_trips_with_one_rule_and_declared_source() {
    let unavailable = crate::run::CauseSource::Unavailable;
    let encoded = serde_json::to_vec(&unavailable).unwrap();
    assert_eq!(
        serde_json::from_slice::<crate::run::CauseSource>(&encoded).unwrap(),
        unavailable
    );
    let causes = StopCause::ALL;
    for cause in causes {
        let name = cause.as_str();
        assert_eq!(
            serde_json::from_value::<StopCause>(json!(name)).unwrap(),
            cause
        );
        let rows = STOP_TABLE.iter().filter(|rule| rule.cause == cause).count();
        assert_eq!(rows, 1, "{name} has {rows} rows");
        assert_ne!(cause.source(), crate::run::CauseSource::Unavailable);
        let source = cause.source();
        let encoded = serde_json::to_vec(&source).unwrap();
        assert_eq!(
            serde_json::from_slice::<crate::run::CauseSource>(&encoded).unwrap(),
            source
        );
    }
    assert_eq!(STOP_TABLE.len(), causes.len());
}

#[test]
fn settlement_reasons_round_trip_against_the_declared_rules() {
    use crate::run::{SETTLEMENT_CLASS_TABLE, SettlementClass};
    for reason in SettlementClass::ALL {
        let encoded = serde_json::to_value(reason).unwrap();
        assert_eq!(encoded.as_str(), Some(reason.as_str()));
        assert_eq!(
            serde_json::from_value::<SettlementClass>(encoded).unwrap(),
            *reason
        );
        assert_eq!(
            SETTLEMENT_CLASS_TABLE
                .iter()
                .filter(|rule| rule.class == *reason)
                .count(),
            1,
        );
        let rule = reason.rule();
        assert_eq!(rule.class, *reason);
        assert_eq!(
            SETTLEMENT_CLASS_TABLE
                .iter()
                .find(|row| row.class == *reason),
            Some(&rule)
        );
        let stop =
            Stop::sealed(None, crate::run::Outcome::ReviewRequired, *reason, Ok(None)).unwrap();
        assert_eq!(reason.release(None), rule.release);
        let encoded = serde_json::to_vec(&stop).unwrap();
        assert_eq!(
            serde_json::from_slice::<Option<Stop>>(&encoded).unwrap(),
            stop
        );
    }
    assert_eq!(SETTLEMENT_CLASS_TABLE.len(), SettlementClass::ALL.len());
}

#[test]
fn one_terminal_classification_binds_reason_stop_source_and_graph_result() {
    use crate::run::{
        CauseKind, CauseSource, DependantRelease, Outcome, SETTLEMENT_CLASS_TABLE, SettlementClass,
    };
    use crate::settlement::{LaneRole, classify::settle};
    for reason in SettlementClass::ALL {
        let encoded = serde_json::to_value(reason).unwrap();
        assert_eq!(
            serde_json::from_value::<SettlementClass>(encoded).unwrap(),
            *reason
        );
        assert_eq!(
            SETTLEMENT_CLASS_TABLE
                .iter()
                .filter(|rule| rule.class == *reason)
                .count(),
            1
        );
        assert!(matches!(
            reason.rule().source,
            CauseSource::Provider | CauseSource::Host | CauseSource::Owner
        ));
    }

    let mut completed_evidence = evidence_for(Outcome::ReviewRequired, None);
    completed_evidence.lane = LaneRole::Reader;
    let completed = settle(&completed_evidence);
    assert_eq!(completed.settlement_class, SettlementClass::Completed);
    assert_eq!(completed.cause_source, CauseSource::Provider);
    assert_eq!(completed.release, DependantRelease::Release);
    assert!(completed.stop.is_none());

    let handoff_missing = settle(&evidence_for(Outcome::Succeeded, None));
    assert_eq!(
        handoff_missing.settlement_class,
        SettlementClass::HandoffMissing
    );
    assert_eq!(handoff_missing.outcome, Outcome::ReviewRequired);
    assert_eq!(
        handoff_missing.stop.as_ref().map(Stop::cause),
        Some(StopCause::HandoffMissing)
    );
    assert_eq!(handoff_missing.release, DependantRelease::Hold);

    let empty = settle(&evidence_for(
        Outcome::ReviewRequired,
        Some(CauseKind::EmptyWriterResult),
    ));
    assert_eq!(empty.settlement_class, SettlementClass::EmptyResult);
    let stop = empty.stop.as_ref().unwrap();
    assert_eq!(stop.cause(), StopCause::EmptyResult);
    assert_eq!(stop.cause().default_next(), NextStep::NewRoute);
    assert_eq!(empty.release, DependantRelease::Hold);

    let blocked_handoff = handoff(HandoffStatus::Blocked, "Needs an owner decision.");
    let mut blocked_evidence = evidence_for(Outcome::Succeeded, Some(CauseKind::Blocked));
    blocked_evidence.handoff = accepted(blocked_handoff);
    let blocked = settle(&blocked_evidence);
    assert_eq!(blocked.settlement_class, SettlementClass::DeclaredStop);
    assert_eq!(blocked.outcome, Outcome::ReviewRequired);
    assert_eq!(blocked.cause_source, CauseSource::Owner);
    assert_eq!(
        blocked.stop.as_ref().map(Stop::cause),
        Some(StopCause::Blocked)
    );
    assert_eq!(blocked.release, DependantRelease::Hold);

    for cause in StopCause::ALL {
        if cause.default_next() == NextStep::Chair {
            assert_eq!(
                SettlementClass::Completed.release(Some(cause)),
                DependantRelease::Hold
            );
        }
    }
}

#[test]
fn host_stops_preserve_complete_handoffs_and_completed_budgets_succeed() {
    use crate::run::{CauseKind, CauseSource, DependantRelease, Outcome};
    use crate::settlement::{GitEvidence, PrimaryCheckout, classify::settle};
    let handoff: Handoff = serde_json::from_value(json!({
        "schema_version": 2, "status": "done", "note": "Delivered and pushed",
        "remaining": [], "decisions": [], "verify": ["Reviewed"]
    }))
    .unwrap();
    for cause in StopCause::ALL
        .into_iter()
        .filter(|cause| cause.source() == CauseSource::Host)
    {
        let stop = Stop::new(cause, Some(handoff.clone())).unwrap();
        assert_eq!(stop.handoff(), Some(&handoff));
    }
    let mut budget = evidence_for(Outcome::Failed, Some(CauseKind::TokenBudget));
    budget.handoff = accepted(handoff.clone());
    let classified = settle(&budget);
    assert_eq!(classified.cause_source, CauseSource::Host);
    assert_eq!(classified.stop.as_ref().unwrap().handoff(), Some(&handoff));
    assert_eq!(classified.outcome, Outcome::Succeeded);
    assert_eq!(classified.release, DependantRelease::Release);

    // Dirty work is a separate signal: it keeps dependants held even when a
    // clean, done declaration arrived before the budget boundary.
    let mut dirty = evidence_for(Outcome::Succeeded, Some(CauseKind::TokenBudget));
    dirty.handoff = accepted(handoff);
    dirty.git = Some(GitEvidence {
        private_view: None,
        input_head: None,
        writer_head: None,
        uncommitted: Some("M src/main.rs".into()),
        uncommitted_paths: vec!["src/main.rs".into()],
        pushed_head: None,
        primary: PrimaryCheckout::NotChecked,
    });
    assert_eq!(settle(&dirty).release, DependantRelease::Hold);
}

#[test]
fn the_spec_table_matches_the_stop_table() {
    let spec = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../docs/specs/run.md"),
    )
    .unwrap();
    let (_, section) = spec.split_once("## What follows a stop").unwrap();
    let mut rows: Vec<(String, String, bool, u8)> = section
        .lines()
        .take_while(|line| !line.starts_with("## "))
        .filter_map(|line| {
            let cells: Vec<&str> = line
                .trim()
                .strip_prefix("| `")?
                .split('|')
                .map(|cell| cell.trim().trim_matches('`'))
                .collect();
            Some((
                cells[0].into(),
                cells[1].into(),
                cells[2] == "yes",
                cells[3].parse().unwrap(),
            ))
        })
        .collect();
    let mut expected: Vec<(String, String, bool, u8)> = STOP_TABLE
        .iter()
        .map(|rule| {
            let step = serde_json::to_value(rule.default).unwrap();
            (
                rule.cause.as_str().into(),
                step["step"].as_str().unwrap().into(),
                rule.pinned,
                rule.retries,
            )
        })
        .collect();
    // Documentation order is presentation; the declared rows and uniqueness matter.
    rows.sort_unstable();
    expected.sort_unstable();
    assert_eq!(rows, expected);
}

const RELEASED: StopFacts = StopFacts {
    retries: 0,
    custody_released: true,
};

fn override_of(cause: StopCause, step: NextStep) -> OnStop {
    OnStop::new([(cause, step)].into())
}

#[test]
fn an_override_moves_only_an_unpinned_cause() {
    let resume = NextStep::SameRoute {
        continuation: Continuation::Resume,
    };
    let none = OnStop::default();
    assert_eq!(
        StopCause::StoppedEarly.next_step(&none, RELEASED),
        NextStep::NewRoute
    );
    assert_eq!(
        StopCause::StoppedEarly.next_step(&override_of(StopCause::StoppedEarly, resume), RELEASED),
        resume
    );
    for pinned in STOP_TABLE
        .iter()
        .filter(|rule| rule.pinned)
        .map(|rule| rule.cause)
    {
        assert_eq!(
            pinned.next_step(&override_of(pinned, resume), RELEASED),
            NextStep::Chair
        );
    }
    assert_eq!(NextStep::NewRoute.continuation(), Some(Continuation::Fresh));
    assert_eq!(resume.continuation(), Some(Continuation::Resume));
    assert_eq!(NextStep::Chair.continuation(), None);
}

/// Every cause, derived from the enum: its default after its same-route
/// retries, one override, and the chair while custody is unproved.
#[test]
fn every_cause_takes_its_default_its_override_and_the_chair_without_custody() {
    let fresh = NextStep::SameRoute {
        continuation: Continuation::Fresh,
    };
    let none = OnStop::default();
    for cause in StopCause::ALL {
        let rule = cause.rule();
        for retries in 0..rule.retries {
            let facts = StopFacts {
                retries,
                custody_released: true,
            };
            assert_eq!(
                cause.next_step(&none, facts),
                NextStep::SameRoute {
                    continuation: rule.retry_continuation
                },
                "{cause} retry {retries}"
            );
        }
        let spent = StopFacts {
            retries: rule.retries,
            custody_released: true,
        };
        assert_eq!(
            cause.next_step(&none, spent),
            rule.default,
            "{cause} default"
        );
        let other = if rule.default == NextStep::Chair {
            NextStep::NewRoute
        } else {
            NextStep::Chair
        };
        let overridden = cause.next_step(&override_of(cause, other), RELEASED);
        assert_eq!(
            overridden,
            if rule.pinned { rule.default } else { other },
            "{cause} override"
        );
        // An override of another cause leaves this one alone.
        let elsewhere = StopCause::ALL
            .into_iter()
            .find(|candidate| *candidate != cause)
            .unwrap();
        assert_eq!(
            cause.next_step(&override_of(elsewhere, other), spent),
            rule.default
        );
        for on_stop in [none.clone(), override_of(cause, fresh)] {
            assert_eq!(
                cause.next_step(&on_stop, StopFacts::default()),
                NextStep::Chair,
                "{cause} without released custody"
            );
        }
    }
}

#[test]
fn unclassified_retries_once_before_advancing_to_a_new_route() {
    let rule = StopCause::Unclassified.rule();
    assert_eq!(rule.retries, 1);
    assert_eq!(rule.default, NextStep::NewRoute);

    let fresh = NextStep::SameRoute {
        continuation: Continuation::Fresh,
    };
    assert_eq!(
        StopCause::Unclassified.next_step(
            &OnStop::default(),
            StopFacts {
                retries: 0,
                custody_released: true,
            },
        ),
        fresh
    );
    assert_eq!(
        StopCause::Unclassified.next_step(
            &OnStop::default(),
            StopFacts {
                retries: 1,
                custody_released: true,
            },
        ),
        NextStep::NewRoute
    );
}

/// The stop table's rows for the two provider causes: a dropped connection is
/// transient and the provider's own, a failed provider store is a host fault
/// the route never retries, and with custody not proved released either goes to
/// the chair whatever the node overrides or has left to retry. The graph's own
/// decision over sealed attempts is pinned in `fabric-runtime`
/// (`transport_and_store_stops_follow_their_rows_through_the_graph`).
// Spec: docs/specs/run.md#what-follows-a-stop
#[test]
fn transport_and_store_rows_hold_the_chair_without_released_custody() {
    use crate::run::{CauseKind, CauseSource};
    let fresh = NextStep::SameRoute {
        continuation: Continuation::Fresh,
    };
    for (kind, source, retried) in [
        (
            CauseKind::ProviderTransportLost,
            CauseSource::Provider,
            true,
        ),
        (CauseKind::ProviderStoreFailed, CauseSource::Host, false),
    ] {
        let cause = StopCause::from(kind);
        let rule = cause.rule();
        assert_eq!(cause.source(), source, "{cause}");
        assert!(!rule.pinned, "{cause}");
        assert_eq!(rule.retries > 0, retried, "{cause}");
        for on_stop in [
            OnStop::default(),
            override_of(cause, fresh),
            override_of(cause, NextStep::NewRoute),
        ] {
            for retries in 0..=rule.retries {
                assert_eq!(
                    cause.next_step(
                        &on_stop,
                        StopFacts {
                            retries,
                            custody_released: false,
                        }
                    ),
                    NextStep::Chair,
                    "{cause} retry {retries}"
                );
            }
        }
        let released = |retries| {
            cause.next_step(
                &OnStop::default(),
                StopFacts {
                    retries,
                    custody_released: true,
                },
            )
        };
        if retried {
            assert_eq!(
                released(0),
                NextStep::SameRoute {
                    continuation: Continuation::Resume
                },
                "{cause}"
            );
            assert_eq!(released(rule.retries), NextStep::NewRoute, "{cause}");
        } else {
            assert_eq!(released(0), NextStep::Chair, "{cause}");
        }
    }
}

#[test]
fn on_stop_reads_a_step_object_or_its_name() {
    let on_stop: OnStop = serde_json::from_value(json!({
        "usage_limited": "chair",
        "process_crash": "same_route",
        "provider_stop": {"step": "new_route"},
        "lost": {"step": "same_route", "continuation": "fresh"},
    }))
    .unwrap();
    assert_eq!(on_stop.get(StopCause::UsageLimited), Some(NextStep::Chair));
    let fresh = NextStep::SameRoute {
        continuation: Continuation::Fresh,
    };
    assert_eq!(on_stop.get(StopCause::ProcessCrash), Some(fresh));
    assert_eq!(
        on_stop.get(StopCause::ProviderStop),
        Some(NextStep::NewRoute)
    );
    assert_eq!(on_stop.get(StopCause::Lost), Some(fresh));
    assert_eq!(on_stop.get(StopCause::Deadline), None);
    let encoded = serde_json::to_value(&on_stop).unwrap();
    assert_eq!(serde_json::from_value::<OnStop>(encoded).unwrap(), on_stop);
    assert!(serde_json::from_value::<OnStop>(json!({"not_a_cause": "chair"})).is_err());
    assert!(serde_json::from_value::<OnStop>(json!({"lost": "park"})).is_err());
}

fn handoff(status: HandoffStatus, note: &str) -> Handoff {
    Handoff {
        schema_version: 2,
        status,
        note: note.into(),
        remaining: vec!["Owner decision".into()],
        decisions: vec![],
        verify: vec![],
        spec_concerns: vec![],
        write_scope: None,
        blocked_on: None,
        extra: Default::default(),
    }
}

/// A launched, process-exited writer with no declaration and no Git evidence.
fn evidence_for(
    outcome: crate::run::Outcome,
    cause: Option<crate::run::CauseKind>,
) -> crate::settlement::SettlementEvidence {
    use crate::settlement::{
        CustodyFacts, HostFacts, IdentityEvidence, IdentityPolicyEffect, LaneRole,
        SETTLEMENT_EVIDENCE_SCHEMA, SettlementEvidence,
    };
    SettlementEvidence {
        schema_version: SETTLEMENT_EVIDENCE_SCHEMA,
        lane: LaneRole::ModelWriter,
        host: HostFacts {
            outcome,
            cause,
            complete: true,
            result_empty: false,
            reason: None,
            terminal_note: None,
            signals: vec![],
            denial: None,
            host_handoff: None,
        },
        handoff: crate::declaration::DeclarationEvidence::Missing,
        declarations: Default::default(),
        git: None,
        custody: CustodyFacts {
            launched: true,
            cancelled: false,
            steered: false,
            cancellation_delivered: Some(true),
            import_cancelled: false,
            process_exit: true,
            stall: None,
            identity: IdentityEvidence {
                conflict: false,
                incomplete: IdentityPolicyEffect::Complete,
                eof_fragment_unsettles: false,
                route: crate::settlement::RouteIdentityFact::Observed,
            },
            done_exit: false,
        },
        policy: crate::settlement::policy::SettlementPolicy::shipped(),
    }
}

/// The last accepted line of a declaration journal.
fn accepted(handoff: Handoff) -> crate::declaration::DeclarationEvidence {
    crate::declaration::DeclarationEvidence::Accepted(Box::new(
        crate::declaration::SealedDeclaration {
            schema_version: crate::declaration::DECLARATION_SCHEMA,
            sequence: 1,
            request_id: "format2".into(),
            digest: CanonicalV1::file_digest(b"format2"),
            defaulted: Vec::new(),
            handoff,
        },
    ))
}

#[test]
fn a_declared_stop_needs_the_handoff_that_declared_it() {
    let blocked = handoff(HandoffStatus::Blocked, "Needs the owner to pick a schema.");
    let stop = Stop::declared(blocked.clone()).unwrap().unwrap();
    assert_eq!(stop.cause(), StopCause::Blocked);
    assert_eq!(stop.note(), Some("Needs the owner to pick a schema."));
    assert_eq!(
        stop.next_step(&OnStop::default(), RELEASED),
        NextStep::Chair
    );
    assert!(
        Stop::declared(handoff(HandoffStatus::Done, "Finished."))
            .unwrap()
            .is_none()
    );
    assert!(Stop::new(StopCause::Blocked, None).is_err());
    assert!(Stop::new(StopCause::StoppedEarly, Some(blocked.clone())).is_err());
    assert!(Stop::new(StopCause::TokenBudget, Some(blocked)).is_ok());
    let wire = json!({"cause": "blocked"});
    assert!(serde_json::from_value::<Stop>(wire).is_err());
    let mut empty = handoff(HandoffStatus::StoppedEarly, "x");
    empty.note = " ".into();
    assert!(Stop::new(StopCause::StoppedEarly, Some(empty)).is_err());
}

/// Invariant: the sealed cause follows what the handoff says blocked it.
#[test]
fn a_blocked_handoff_seals_the_cause_its_blocked_on_names() {
    for (kind, cause) in [
        (Some("environment"), StopCause::BlockedEnvironment),
        (Some("dependency"), StopCause::BlockedDependency),
        (Some("owner_decision"), StopCause::Blocked),
        (Some("capability"), StopCause::Blocked),
        (Some("weather"), StopCause::Blocked),
        (None, StopCause::Blocked),
    ] {
        let mut blocked = handoff(HandoffStatus::Blocked, "The shared lock.");
        if let Some(kind) = kind {
            blocked.blocked_on = Some(serde_json::from_value(json!(kind)).unwrap());
        }
        let stop = Stop::declared(blocked.clone()).unwrap().unwrap();
        assert_eq!(stop.cause(), cause, "{kind:?}");
        assert!(Stop::new(cause, Some(blocked)).is_ok(), "{kind:?}");
    }
    let mut stopped = handoff(HandoffStatus::StoppedEarly, "Out of room.");
    stopped.blocked_on = Some(serde_json::from_value(json!("environment")).unwrap());
    let stop = Stop::declared(stopped.clone()).unwrap().unwrap();
    assert_eq!(stop.cause(), StopCause::StoppedEarly);
    assert!(Stop::new(StopCause::BlockedEnvironment, Some(stopped)).is_err());
}

#[test]
fn records_refuse_values_outside_their_bounds() {
    let project = ProjectId::from_bytes([7; 16]);
    assert!(WorkKey::new(project, "g", "n", 0).is_err());
    assert!(WorkKey::new(project, "", "n", 1).is_err());
    assert!(WorkKey::new(project, "g", "a/b", 1).is_err());
    assert!(WorkKey::new(project, "g".repeat(65), "n", 1).is_err());
    let key = WorkKey::new(project, "w2a", "implement", 2).unwrap();
    assert_eq!(key.to_string(), "w2a/implement#2");
    assert_eq!(key.next_attempt().unwrap().attempt(), 3);
    let mut wire = serde_json::to_value(&key).unwrap();
    wire["attempt"] = json!(0);
    assert!(serde_json::from_value::<WorkKey>(wire).is_err());
    assert!(Pause::new(PauseCause::LoopPaused, None, "").is_err());
    assert!(Pause::new(PauseCause::LoopPaused, Some("a b".into()), "Paused.").is_err());
    let oid = GitOid::parse(&"a".repeat(40)).unwrap();
    assert!(FindingDecision::new("", FindingDisposition::Act, "Fix.", oid, Some(oid)).is_err());
    assert!(FindingDecision::new("f1", FindingDisposition::Act, "", oid, Some(oid)).is_err());
}

/// Encode canonically, decode, and compare; then add an unknown field and
/// decode again. `keeps` says whether the record retains that field.
fn round_trip<T>(value: &T, keeps: bool)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = CanonicalV1::bytes(value).unwrap();
    let decoded: T = decode(bytes.as_bytes(), Limits::default()).unwrap();
    assert_eq!(&decoded, value);
    assert_eq!(CanonicalV1::bytes(&decoded).unwrap(), bytes);

    let mut wire: Value = serde_json::from_slice(bytes.as_bytes()).unwrap();
    wire.as_object_mut()
        .unwrap()
        .insert("from_a_newer_writer".into(), json!({"kept": true}));
    let newer = serde_json::to_vec(&wire).unwrap();
    let decoded: T = decode(&newer[..], Limits::default()).unwrap();
    let again: Value =
        serde_json::from_slice(CanonicalV1::bytes(&decoded).unwrap().as_bytes()).unwrap();
    if keeps {
        assert_eq!(again, wire);
    } else {
        assert_eq!(&decoded, value);
    }
}

#[test]
fn each_record_round_trips_and_keeps_an_unknown_field() {
    let key = WorkKey::new(ProjectId::from_bytes([7; 16]), "w2a", "implement", 1).unwrap();
    round_trip(&key, false);
    for step in [
        NextStep::SameRoute {
            continuation: Continuation::Resume,
        },
        NextStep::SameRoute {
            continuation: Continuation::Fresh,
        },
        NextStep::NewRoute,
        NextStep::Chair,
    ] {
        round_trip(&step, false);
    }
    let mut blocked = handoff(HandoffStatus::Blocked, "Needs an owner decision.");
    blocked.extra.insert("future".into(), json!(1));
    round_trip(&Stop::declared(blocked).unwrap().unwrap(), true);
    round_trip(&Stop::new(StopCause::Lost, None).unwrap(), true);
    round_trip(&Limit::new(3, Layer::Launch, LimitStrength::Default), true);
    let head = GitOid::parse(&"a".repeat(40)).unwrap();
    let base = GitOid::parse(&"b".repeat(64)).unwrap();
    round_trip(
        &FindingDecision::new(
            "lens-1/F3",
            FindingDisposition::Replace,
            "Replace the guard with one owner.",
            head,
            Some(base),
        )
        .unwrap(),
        true,
    );
    round_trip(
        &FindingDecision::new(
            "lens-1/F4",
            FindingDisposition::Act,
            "No base recorded.",
            head,
            None,
        )
        .unwrap(),
        true,
    );
    round_trip(
        &Pause::new(
            PauseCause::Stop(StopCause::Blocked),
            Some("implement".into()),
            "writer implement is blocked; inspect its handoff",
        )
        .unwrap(),
        true,
    );
    round_trip(
        &Pause::new(PauseCause::ContinuationBudget, None, "Budget spent.").unwrap(),
        true,
    );
}

/// A lane that worked outside its bound worktree (#3611) must not read as a
/// completed review: a bare `ReviewRequired` derives `Completed`, which
/// releases graph dependants, so the stray-work signal has its own reason that
/// keeps them held.
#[test]
fn stray_work_holds_dependants_instead_of_completing() {
    use crate::run::{CauseSource, DependantRelease, Outcome, SettlementClass, SettlementSignal};
    use crate::settlement::{GitEvidence, LaneRole, PrimaryCheckout, classify::settle};
    let mut evidence = evidence_for(Outcome::ReviewRequired, None);
    evidence.lane = LaneRole::Reader;
    evidence.git = Some(GitEvidence {
        private_view: None,
        input_head: None,
        writer_head: None,
        uncommitted: None,
        uncommitted_paths: Vec::new(),
        pushed_head: None,
        primary: PrimaryCheckout::Review {
            note: "primary checkout moved without a bound-branch commit".into(),
        },
    });
    let stray = settle(&evidence);
    assert_eq!(stray.settlement_class, SettlementClass::StrayWork);
    assert_eq!(stray.outcome, Outcome::ReviewRequired);
    assert_eq!(stray.cause_source, CauseSource::Host);
    assert_eq!(stray.release, DependantRelease::Hold);
    assert_eq!(SettlementSignal::StrayWork.as_str(), "stray_work");
}

/// A declared writer stop restarts with its edits whether or not it committed
/// them, while a host custody fact still outranks the writer's account.
#[test]
fn a_declared_stop_survives_uncommitted_edits_but_not_uncertain_custody() {
    use crate::run::Outcome;
    let stopped = Handoff::from_json(
        br#"{"schema_version":2,"status":"stopped_early","note":"n","remaining":["r"],"decisions":[],"verify":[]}"#,
    )
    .unwrap();
    let cause = |outcome, handoff: Option<&Handoff>| {
        let reason = if handoff.is_some_and(Handoff::unfinished) {
            crate::run::SettlementClass::DeclaredStop
        } else {
            crate::run::SettlementClass::UncommittedWork
        };
        Stop::sealed(None, outcome, reason, Ok(handoff.cloned()))
            .unwrap()
            .map(|stop| stop.cause())
    };
    for outcome in [Outcome::ReviewRequired, Outcome::Uncommitted] {
        assert_eq!(
            cause(outcome, Some(&stopped)),
            Some(StopCause::StoppedEarly),
            "{outcome:?}"
        );
    }
    assert_eq!(
        cause(Outcome::Uncommitted, None),
        Some(StopCause::Uncommitted)
    );
    for (outcome, host) in [
        (Outcome::Lost, StopCause::Lost),
        (Outcome::Unsettled, StopCause::Unsettled),
        (Outcome::Quarantined, StopCause::Quarantined),
    ] {
        assert_eq!(cause(outcome, Some(&stopped)), Some(host), "{outcome:?}");
    }
}

#[test]
fn handoff_write_scope_report_round_trips_full_and_compact_shapes() {
    use crate::{
        PathWire,
        handoff::{Handoff, HandoffStatus, WriteScopeReport},
        policy::Strength,
    };
    let path =
        PathWire::from_relative(&provenant_core::RelativePath::parse("outside.txt").unwrap())
            .unwrap();
    let reports = [
        WriteScopeReport::Full {
            schema_version: 1,
            code: "WRITE_SCOPE".into(),
            base: "1".repeat(40),
            head: "2".repeat(40),
            strength: Strength::Warn,
            source: crate::provenance::Source {
                layer: Layer::Project,
                origin: Some(".provenant/policy.toml".to_owned()),
            },
            out_of_scope_paths: vec![path],
        },
        WriteScopeReport::Compact {
            code: "WRITE_SCOPE".into(),
            strength: Strength::Warn,
            source: crate::provenance::Source {
                layer: Layer::Project,
                origin: Some(".provenant/policy.toml".to_owned()),
            },
            paths_artifact: "policy-write-scope.json".into(),
            out_of_scope_count: 1,
            paths_omitted_from_handoff: true,
        },
    ];
    for report in reports {
        let mut handoff = Handoff {
            schema_version: 2,
            status: HandoffStatus::Done,
            note: "finished".into(),
            remaining: Vec::new(),
            decisions: Vec::new(),
            verify: Vec::new(),
            spec_concerns: Vec::new(),
            write_scope: Some(report),
            blocked_on: None,
            extra: Default::default(),
        };
        let wire = serde_json::to_value(&handoff).unwrap();
        let decoded: Handoff = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded, handoff);
        let mut malformed = wire;
        malformed["write_scope"]["strength"] = json!("invalid");
        let bytes = serde_json::to_vec(&malformed).unwrap();
        assert!(matches!(
            crate::json::decode::<Handoff, _>(bytes.as_slice(), Limits::default()),
            Err(crate::json::DecodeError::Typed { .. })
        ));
        handoff.write_scope = None;
        assert_eq!(
            serde_json::from_value::<Handoff>(serde_json::to_value(&handoff).unwrap()).unwrap(),
            handoff
        );
    }
}

#[test]
fn lane_token_refused_stops_after_one_retry_even_under_on_stop_same_route() {
    let fresh = NextStep::SameRoute {
        continuation: Continuation::Fresh,
    };
    let same_route = override_of(StopCause::LaneTokenRefused, fresh);
    assert_eq!(
        StopCause::LaneTokenRefused.next_step(
            &same_route,
            StopFacts {
                retries: 0,
                custody_released: true,
            },
        ),
        fresh
    );
    assert_eq!(
        StopCause::LaneTokenRefused.next_step(
            &same_route,
            StopFacts {
                retries: 1,
                custody_released: true,
            },
        ),
        NextStep::Chair
    );
    let chair = override_of(StopCause::LaneTokenRefused, NextStep::Chair);
    assert_eq!(
        StopCause::LaneTokenRefused.next_step(
            &chair,
            StopFacts {
                retries: 0,
                custody_released: true,
            },
        ),
        NextStep::Chair
    );
}
