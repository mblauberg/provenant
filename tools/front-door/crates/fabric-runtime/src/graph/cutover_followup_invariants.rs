use super::*;
use serde_json::json;
use std::convert::Infallible;

fn pinned_depletion_document() -> GraphDocument {
    serde_json::from_value(json!({
        "schema_version": 1, "graph_id": "pinned-tier",
        "nodes": [{
            "id": "writer", "access":"worktree_write", "prompt":"work",
            "worktree":".worktrees/writer",
            "attempt":{"account":"pinned"},
            "route":{"adapter":"claude","model":"claude/claude-sonnet-5-5",
                     "account":"pinned","tier":"senior"}
        }]
    }))
    .unwrap()
}

// Spec: docs/specs/routing.md#accounts-and-credentials
#[test]
fn depletion_keeps_the_pinned_account_and_refuses_a_higher_tier_candidate() {
    use provenant_records::StopCause;
    use provenant_routing::{ModelId, Readiness, ReadinessFact, Stopped};
    for pinned in [true, false] {
        let mut document = pinned_depletion_document();
        if !pinned {
            document.nodes[0].attempt = None;
            let first = document.nodes[0].route.take().unwrap();
            document.nodes[0].routes = Some(vec![
                first,
                serde_json::from_value(json!({
                    "adapter":"codex", "model":"codex/gpt-6.1-terra", "account":"next-account"
                }))
                .unwrap(),
            ]);
        }
        let limits = crate::config::GraphLimits::default();
        let (plan, _) = validate_flat_plan(&document, &limits).unwrap();
        let mut checkpoint =
            transitions::initial_checkpoint(&document, &plan, "digest".into(), None, None);
        checkpoint.nodes[0].state = NodeState::Failed;
        checkpoint.nodes[0].attempts.push(GraphAttempt {
            placement_host: None,
            placement_host_id: None,
            extra: Default::default(),
            host_refused_before_acceptance: false,
            launched: true,
            review_substitution: false,
            key: AttemptKey {
                extra: Default::default(),
                retry_generation: None,
                previous_attempt_ref: None,
                graph_id: document.graph_id.clone(),
                node_id: "writer".into(),
                route_index: 0,
                attempt: 1,
            },
            escalation_rung: None,
            route: plan.nodes[0].routes[0].clone(),
            state: AttemptState::Terminal,
            attempt_ref: Some("provider/1".into()),
            outcome: Some(GraphAttemptOutcome::UsageLimited),
            launch_actor: "chair".into(),
            input_cap: None,
            input_cap_source: None,
            input_manifest: None,
            usage: None,
            settled: 1,
            stop: Some(StopCause::UsageLimited),
            cause: None,
        });
        let same_model = ModelId::parse("claude/claude-sonnet-5-5").unwrap();
        let higher_model = ModelId::parse("claude/claude-opus-5-5").unwrap();
        let config: provenant_routing::RoutingConfig = serde_json::from_value(json!({
            "pools": {
                "senior": [{"model":"claude/claude-sonnet-5-5","weight":1,"efforts":[]}],
                "principal": [{"model":"claude/claude-opus-5-5","weight":1,"efforts":[]}]
            },
            "depletion": {
                "rungs":["same_model_other_account","adjacent_tier"],
                "tiers":["senior","principal"],
                "adjacent":["higher"]
            }
        }))
        .unwrap();
        let facts = next_step::DepletionFacts {
            catalogue: provenant_routing::Catalogue::bundled().unwrap(),
            config,
            stopped: Stopped {
                model: same_model.clone(),
                account: Some("pinned".into()),
                effort: None,
                tier: Some("senior".into()),
                family: None,
            },
            readiness: vec![
                ReadinessFact {
                    model: same_model,
                    account: Some("other".into()),
                    state: Readiness::Ready,
                },
                ReadinessFact {
                    model: higher_model.clone(),
                    account: Some("pinned".into()),
                    state: Readiness::Ready,
                },
            ],
            tried: Vec::new(),
            host_native: Vec::new(),
            exclusions: Vec::new(),
            intent: Default::default(),
            confidential: false,
            now: provenant_core::WallTime::from_unix_seconds(100).unwrap(),
            pin: provenant_routing::RoutePin::default(),
        };
        let eligible = |facts: &next_step::DepletionFacts| {
            provenant_routing::next_after_depletion(&provenant_routing::DepletionInput {
                catalogue: &facts.catalogue,
                config: &facts.config,
                stopped: &facts.stopped,
                cause: provenant_routing::DepletionCause::UsageLimited,
                facts: &facts.readiness,
                tried: &facts.tried,
                host_native: &facts.host_native,
                exclusions: &facts.exclusions,
                intent: facts.intent,
                confidential: facts.confidential,
                now: facts.now,
            })
        };
        let mut no_pin = facts.clone();
        no_pin.stopped.account = None;
        assert!(
            matches!(
                eligible(&no_pin),
                provenant_routing::DepletionStep::Handoff(_)
            ),
            "the spare account is an otherwise eligible candidate"
        );
        let mut high_only = facts.clone();
        high_only
            .readiness
            .retain(|fact| fact.model == higher_model);
        high_only.stopped.account = None;
        assert!(
            matches!(
                eligible(&high_only),
                provenant_routing::DepletionStep::Handoff(_)
            ),
            "the higher tier is an otherwise eligible candidate"
        );

        let mut reads = 0;
        let mut lookup = |_request: next_step::DepletionRequest<'_>| {
            reads += 1;
            Ok(Some(facts.clone()))
        };
        let (_, settled) = next_step::settle_stop(
            &document,
            &plan,
            &checkpoint,
            &limits,
            &provenant_config::PortTable::builtin().worktree_layout,
            &mut lookup,
        )
        .expect("depletion stop must settle");
        assert_eq!(reads, 1);
        if pinned {
            assert_eq!(settled.nodes[0].state, NodeState::Failed);
            assert!(settled.nodes[0].stop_fence);
            assert!(settled.expansions.iter().all(|e| {
                e.patch
                    .as_ref()
                    .and_then(|patch| patch.restart.as_ref())
                    .is_none()
            }));
        } else {
            let patch = settled
                .expansions
                .iter()
                .find_map(|expansion| expansion.patch.as_ref())
                .expect("depletion restarts with the other account");
            let replacement = patch.replaced.first().expect("replacement node");
            let routes = replacement.routes.as_ref().expect("replacement routes");
            assert_eq!(routes[0].account.as_deref(), Some("other"));
            assert!(
                routes
                    .iter()
                    .any(|route| route.account.as_deref() == Some("next-account")),
                "an untried route keeps its own account selector"
            );
            assert!(
                routes
                    .iter()
                    .all(|route| route.tier.as_deref() != Some("principal")),
                "depletion cannot silently spend a higher tier"
            );
        }
    }
}

fn review_shape_minima(lenses: &[&str]) -> std::collections::BTreeMap<String, usize> {
    use std::collections::BTreeMap;
    let library = template::TemplateLibrary::bundled();
    let resolvers = BTreeMap::from([
        ("review-frame".to_owned(), vec!["false".to_owned()]),
        ("review-verify".to_owned(), vec!["true".to_owned()]),
        ("review-synthesis".to_owned(), vec!["false".to_owned()]),
        (
            "review-verifiers".to_owned(),
            vec!["1".to_owned(), "2".to_owned()],
        ),
        (
            "review-panel".to_owned(),
            lenses.iter().map(|lens| (*lens).to_owned()).collect(),
        ),
    ]);
    let mut resolvers = resolvers;
    for lens in lenses {
        resolvers.insert(format!("review-advice-{lens}"), vec![String::new()]);
    }
    let node = template::Compiler {
        library: &library,
        resolvers: &resolvers,
    }
    .compile(&json!({"id":"shape","use":"review-shape"}))
    .unwrap();
    node.composite
        .unwrap()
        .nodes
        .into_iter()
        .filter(|node| matches!(node.id.as_str(), "lenses" | "verify"))
        .map(|node| (node.id, node.composite.unwrap().min_successful.unwrap()))
        .collect()
}

#[test]
fn review_panel_minimum_defaults_to_all_lenses_but_one_and_verification_to_one() {
    for lenses in [
        vec!["security"],
        vec!["security", "tests"],
        vec!["security", "tests", "adversarial"],
    ] {
        let minima = review_shape_minima(&lenses);
        assert_eq!(
            minima.get("lenses"),
            Some(&template::default_review_minimum(lenses.len())),
            "{lenses:?}"
        );
        assert_eq!(
            minima.get("lenses"),
            Some(&lenses.len().saturating_sub(1).max(1))
        );
        assert_eq!(minima.get("verify"), Some(&1), "{lenses:?}");
    }
}

fn ci_waiting_document() -> GraphDocument {
    serde_json::from_value(json!({
        "schema_version":1, "graph_id":"cancel-waiting",
        "nodes":[{
            "id":"ci", "kind":"gate", "access":"read_only",
            "condition":{"type":"ci","target":"feature/x"}
        }]
    }))
    .unwrap()
}

struct WaitingOwner;
impl CiStatus for WaitingOwner {
    fn host_stamp(&self) -> Option<CiHostStamp> {
        Some(CiHostStamp {
            extra: Default::default(),
            boot_identity: "fixture".into(),
            host_monotonic_micros: 1,
        })
    }
    fn observe_ci(
        &mut self,
        _target: &str,
        _checks: &[String],
        _: bool,
        _: usize,
        _: usize,
    ) -> CiObservation {
        CiObservation {
            quota_reset_at: None,
            extra: Default::default(),
            state: CiState::Pending,
            summary: "checks pending".into(),
            head_sha: Some("1111111111111111111111111111111111111111".into()),
            failed_checks: Vec::new(),
            check_names: Vec::new(),
            truncated: false,
        }
    }
}
impl AttemptOwner for WaitingOwner {
    type Error = Infallible;
    fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
        provenant_config::PortTable::builtin().worktree_layout
    }
    fn actor(&self) -> String {
        "fixture".into()
    }
    fn wall_now(&self) -> Option<provenant_core::WallTime> {
        provenant_core::WallTime::from_unix_seconds(100).ok()
    }
    fn ci_status(&mut self) -> Option<&mut dyn CiStatus> {
        Some(self)
    }
    fn observe_or_start(
        &mut self,
        _key: &AttemptKey,
        _node: NodeInput<'_>,
        _route: &GraphRoute,
        _access: AccessMode,
        _worktree: Option<&str>,
        _replay: Replay<'_>,
    ) -> Result<AttemptObservation, Self::Error> {
        Ok(AttemptObservation::Pending { attempt_ref: None })
    }
}

#[test]
fn a_cancel_after_checkpoint_reload_stops_a_waiting_graph() {
    use provenant_os::{clock::SystemClock, fs::SystemPathResolver};
    use std::os::unix::fs::PermissionsExt;

    let temp = crate::test_support::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([2; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document = ci_waiting_document();
    let limits = crate::config::GraphLimits::default();

    // First process persists the waiting gate, then exits without settling it.
    let mut owner = WaitingOwner;
    {
        let mut journal =
            FileJournal::open(&root, project, &document.graph_id, budget, &cancel, &clock).unwrap();
        journal
            .bind(GraphExecution {
                peer_origin_context: None,
                peer_submission_digest: None,
                requester_path: None,
                extra: Default::default(),
                bases: None,
                directory: inputs.checkout.clone(),
                document: document.clone(),
            })
            .unwrap();
        let waiting = advance_with_budget(
            &document,
            &mut owner,
            &mut journal,
            &limits,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(waiting.status, GraphStatus::Pending);
        assert_eq!(
            waiting.checkpoint.nodes[0].ci.as_ref().unwrap().state,
            CiState::Pending
        );
    }

    // Reload the saved graph after that interruption, then cancel it.
    {
        let mut journal =
            FileJournal::open(&root, project, &document.graph_id, budget, &cancel, &clock).unwrap();
        let mut checkpoint = journal.load(&document.graph_id).unwrap().unwrap();
        checkpoint.cancelled = true;
        journal.save(&checkpoint).unwrap();
    }
    let cancelled = {
        let mut journal =
            FileJournal::open(&root, project, &document.graph_id, budget, &cancel, &clock).unwrap();
        advance_with_budget(
            &document,
            &mut owner,
            &mut journal,
            &limits,
            &Default::default(),
        )
        .unwrap()
    };
    assert_eq!(cancelled.status, GraphStatus::Cancelled);
}
