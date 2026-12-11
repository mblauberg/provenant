#[cfg(test)]
#[allow(unused_imports, dead_code)] // Included by the custom worktree driver without a test harness.
mod graph_writer_admission_tests {
    use super::run_owner::{durable_launch_refusal, launch_refusal};
    use super::*;
    use provenant_confinement::worktrees::WorktreeError;
    use provenant_os::fs::FsError;
    use std::{path::PathBuf, time::Duration};

    // Spec: docs/specs/fabric.md#graph-admission-and-refusal-causes
    #[test]
    fn prepatched_run_preserves_admission_refusal_in_cli_diagnostic()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::coordination::facade::DispatchRefusalFact;
        use provenant_fabric_runtime::graph::{self, GraphDocument};
        struct Free;
        impl WorkerObserver for Free {
            fn observe_roots(
                &self,
                roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy>
            {
                roots
                    .iter()
                    .cloned()
                    .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
                    .collect()
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let mut factory = Factory {
            context: Context::open(roots, &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &Free,
        };
        let mut base: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 2, "graph_id": "typed-refusal", "nodes": [
                {"id":"one","prompt":"one","access":"read_only","route":{"alias":"fixture"}},
                {"id":"two","prompt":"two","access":"read_only","route":{"alias":"fixture"}}
            ]
        }))?;
        graph::patch::submission(
            &mut base,
            "submit:typed-refusal",
            &factory.context.config.graph.limits,
            factory.context.port_table.worktree_layout.clone(),
        )?;
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        for case in [
            "schema",
            "composite",
            "cycle",
            "writer",
            "plan",
            "output",
            "envelope",
            "structural",
        ] {
            let mut value = serde_json::to_value(&base)?;
            match case {
                "schema" => {
                    value["schema_version"] = 1.into();
                    value["review_base"] = serde_json::json!("main");
                }
                "composite" => {
                    value["nodes"][0] =
                        serde_json::json!({"id":"one","kind":"loop","access":"read_only"})
                }
                "cycle" => {
                    value["nodes"][0]["depends_on"] = serde_json::json!(["two"]);
                    value["nodes"][1]["depends_on"] = serde_json::json!(["one"]);
                }
                // Missing dependencies fail earlier during composite name resolution.
                // A zero deadline reaches the flat-plan validator instead.
                "plan" => value["nodes"][0]["deadline_seconds"] = serde_json::json!(0),
                "writer" => value["nodes"][0]["access"] = serde_json::json!("worktree_write"),
                "output" => {
                    value["nodes"][1]["depends_on"] = serde_json::json!(["one"]);
                    value["nodes"][1]["inputs"] =
                        serde_json::json!([{"node":"one","outputs":["commit"]}]);
                }
                "envelope" => {
                    factory.context.config.graph.limits.nodes = 2048;
                    value["nodes"] = (0..1024).map(|index| serde_json::json!({
                        "id":format!("node-{index}"), "prompt":"x", "access":"read_only", "route":{"alias":"fixture"}
                    })).collect();
                }
                "structural" => factory.context.config.graph.limits.nodes = 1,
                _ => unreachable!(),
            }
            let path = rig.project.join(format!("{case}.json"));
            std::fs::write(&path, serde_json::to_vec(&value)?)?;
            let error = factory
                .graph(
                    GraphInput::Run {
                        extra: Default::default(),
                        document: path,
                    },
                    budget,
                    &cancel,
                )
                .unwrap_err();
            let fact = match &error {
                FacadeError::DispatchRefused {
                    fact: Some(fact), ..
                } => fact,
                other => panic!("{case}: {other:?}"),
            };
            assert!(
                match case {
                    "schema" => matches!(fact, DispatchRefusalFact::GraphSchema),
                    "composite" => matches!(fact, DispatchRefusalFact::GraphComposite),
                    "cycle" => matches!(fact, DispatchRefusalFact::GraphCycle { .. }),
                    "writer" => matches!(fact, DispatchRefusalFact::GraphWriterWorktree { .. }),
                    "plan" => matches!(fact, DispatchRefusalFact::GraphPlan),
                    "output" => matches!(fact, DispatchRefusalFact::GraphOutputKind(_)),
                    "envelope" => matches!(fact, DispatchRefusalFact::GraphEnvelope),
                    "structural" => matches!(fact, DispatchRefusalFact::GraphStructuralLimit(_)),
                    _ => false,
                },
                "{case}: {fact:?}"
            );
            let diagnostic = error.diagnostic();
            assert!(
                diagnostic.detail.is_some() && diagnostic.next.is_some(),
                "{case}"
            );
        }
        Ok(())
    }

    // Spec: docs/specs/fabric.md#graph-admission-and-refusal-causes
    #[test]
    fn facade_resume_persists_lowered_structural_limit_and_recovers()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{self, GraphJournal};
        use provenant_records::pause::PauseCause;

        struct Pending(provenant_core::ActorId);
        impl graph::AttemptOwner for Pending {
            type Error = std::convert::Infallible;
            fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
                provenant_config::PortTable::builtin().worktree_layout
            }
            fn actor(&self) -> String {
                self.0.to_string()
            }
            fn observe_or_start(
                &mut self,
                _: &graph::AttemptKey,
                _: graph::NodeInput<'_>,
                _: &graph::GraphRoute,
                _: graph::AccessMode,
                _: Option<&str>,
                _: graph::Replay<'_>,
            ) -> Result<graph::AttemptObservation, Self::Error> {
                Ok(graph::AttemptObservation::Pending { attempt_ref: None })
            }
        }
        struct Free;
        impl WorkerObserver for Free {
            fn observe_roots(
                &self,
                roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy>
            {
                roots
                    .iter()
                    .cloned()
                    .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
                    .collect()
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let mut factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &Free,
        };
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        let mut document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "graph_id": "limit-resume", "nodes": [
                {"id":"one","prompt":"one","access":"read_only","route":{"adapter":"fixture","model":"fixture/model"}},
                {"id":"two","prompt":"two","access":"read_only","route":{"adapter":"fixture","model":"fixture/model"}}
            ]
        }))?;
        graph::patch::submission(
            &mut document,
            "submit:limit-resume",
            &factory.context.config.graph.limits,
            factory.context.port_table.worktree_layout.clone(),
        )?;
        let project = factory.context.identity.project;
        let mut journal = graph::FileJournal::open(
            &roots.state,
            project,
            &document.graph_id,
            budget,
            &cancel,
            &factory.clock,
        )?;
        journal.bind(graph::GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.clone(),
            document: document.clone(),
        })?;
        graph::advance_with_budget(
            &document,
            &mut Pending(factory.context.identity.inbox.actor),
            &mut journal,
            &Default::default(),
            &Default::default(),
        )?;
        drop(journal);
        std::fs::write(
            rig.state.join("config.toml"),
            "schema_version=1\n[knobs]\n'domains.wait.advance'='off'\n",
        )?;
        let before =
            graph::FileJournal::read_checkpoint(&roots.state, project, "limit-resume")?.unwrap();
        for reason in [
            super::progress::WakeReason::Status,
            super::progress::WakeReason::Output,
            super::progress::WakeReason::Result,
        ] {
            assert_eq!(
                super::unified::graph_wait::wake_graph_for_reader(
                    &factory,
                    "limit-resume",
                    reason,
                    budget,
                    &cancel
                ),
                super::progress::WakeOutcome::Idle
            );
            assert_eq!(
                graph::FileJournal::read_checkpoint(&roots.state, project, "limit-resume")?
                    .unwrap(),
                before
            );
        }
        std::fs::write(rig.state.join("config.toml"), "schema_version=1\n")?;
        factory.context.config.graph.limits.nodes = 1;
        let resume = || GraphInput::Resume {
            extra: Default::default(),
            document: "limit-resume".into(),
            extend: vec![],
        };
        let paused = factory.graph(resume(), budget, &cancel)?;
        assert_eq!(
            paused.checkpoint.pause_cause(),
            Some(PauseCause::StructuralLimit)
        );
        assert_eq!(
            graph::FileJournal::read_checkpoint(&roots.state, project, "limit-resume")?
                .unwrap()
                .pause_cause(),
            Some(PauseCause::StructuralLimit)
        );
        assert_eq!(
            super::unified::graph_wait::wake_in_host(
                &mut factory,
                budget,
                &cancel,
                super::progress::WakeSubjectRef::Graph {
                    project,
                    id: "limit-resume".into()
                },
                super::progress::WakeReason::Status,
            ),
            super::progress::WakeOutcome::Idle
        );
        assert_eq!(
            graph::FileJournal::read_checkpoint(&roots.state, project, "limit-resume")?
                .unwrap()
                .pause_cause(),
            Some(PauseCause::StructuralLimit)
        );
        factory.context.config.graph.limits.nodes =
            provenant_fabric_runtime::config::GraphLimits::default().nodes;
        let resumed = factory.graph(resume(), budget, &cancel)?;
        assert_ne!(
            resumed.checkpoint.pause_cause(),
            Some(PauseCause::StructuralLimit)
        );

        // A writer advances the persisted revision after the first read but
        // before the wake acquires its journal lock. The locked re-read must
        // reject it, and another writer cannot acquire the held journal.
        struct RacingJournal<'a> {
            root: &'a provenant_core::StateRoot,
            project: provenant_core::ProjectId,
            start: std::sync::mpsc::Sender<()>,
            finished: std::sync::mpsc::Receiver<Result<(), String>>,
            journal: Option<graph::FileJournal>,
        }
        impl super::progress::WakeSource for RacingJournal<'_> {
            fn reconcile(
                &mut self,
                _: &super::progress::WakeSubjectRef,
                _: super::progress::WakeReason,
            ) -> Result<(), super::progress::WakeOutcome> {
                Ok(())
            }
            fn claim(
                &mut self,
                _: &super::progress::WakeSubjectRef,
                _: provenant_core::Deadline,
            ) -> super::progress::WakeClaim {
                let before =
                    graph::FileJournal::read_checkpoint(self.root, self.project, "limit-resume")
                        .unwrap()
                        .unwrap();
                self.start.send(()).unwrap();
                self.finished.recv().unwrap().unwrap();
                self.journal = Some(
                    graph::FileJournal::try_open(self.root, self.project, "limit-resume").unwrap(),
                );
                super::progress::WakeClaim::Ready {
                    revision: graph::patch::revision(&before),
                }
            }
            fn live_revision(&self, _: &super::progress::WakeSubjectRef) -> u64 {
                assert!(self.journal.is_some());
                assert!(
                    graph::FileJournal::try_open(self.root, self.project, "limit-resume")
                        .err()
                        .is_some_and(|error| error.is_lock_timeout())
                );
                graph::patch::revision(
                    &graph::FileJournal::read_checkpoint(self.root, self.project, "limit-resume")
                        .unwrap()
                        .unwrap(),
                )
            }
            fn advance(
                &mut self,
                _: &super::progress::WakeSubjectRef,
                _: super::progress::WakeReason,
                _: provenant_core::Deadline,
            ) -> super::progress::WakeOutcome {
                panic!("a stale wake must not advance")
            }
        }
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let state = &roots.state;
            scope.spawn(move || {
                let result = (|| -> Result<(), String> {
                    start_rx.recv().map_err(|error| error.to_string())?;
                    let mut writer = graph::FileJournal::try_open(state, project, "limit-resume")
                        .map_err(|error| error.to_string())?;
                    let mut checkpoint = writer
                        .load("limit-resume")
                        .map_err(|error| error.to_string())?
                        .ok_or("missing checkpoint")?;
                    checkpoint.expansions.push(
                        serde_json::from_value(serde_json::json!({"source":"one", "nodes":[]}))
                            .map_err(|error| error.to_string())?,
                    );
                    writer
                        .save(&checkpoint)
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })();
                finished_tx.send(result).unwrap();
            });
            let mut source = RacingJournal {
                root: &roots.state,
                project,
                start: start_tx,
                finished: finished_rx,
                journal: None,
            };
            assert_eq!(
                super::progress::wake_subject(
                    super::progress::WakeSubjectRef::Graph {
                        project,
                        id: "limit-resume".into()
                    },
                    super::progress::WakeReason::Wait,
                    budget.deadline(),
                    &mut source,
                ),
                super::progress::WakeOutcome::Skipped {
                    code: "STALE_REVISION".into()
                }
            );
        });
        Ok(())
    }

    // Spec: docs/specs/agent-native.md#31-who-advances-a-graph
    #[test]
    fn a_read_verb_advances_a_graph_only_when_its_recorded_state_is_behind()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::unified::graph_wait::{WakeScope, read_wake_scope};
        use provenant_fabric_runtime::graph::{self, GraphJournal};

        struct Launched(provenant_core::ActorId, String);
        impl graph::AttemptOwner for Launched {
            type Error = std::convert::Infallible;
            fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
                provenant_config::PortTable::builtin().worktree_layout
            }
            fn actor(&self) -> String {
                self.0.to_string()
            }
            fn observe_or_start(
                &mut self,
                _: &graph::AttemptKey,
                _: graph::NodeInput<'_>,
                _: &graph::GraphRoute,
                _: graph::AccessMode,
                _: Option<&str>,
                _: graph::Replay<'_>,
            ) -> Result<graph::AttemptObservation, Self::Error> {
                Ok(graph::AttemptObservation::Pending {
                    attempt_ref: Some(self.1.clone()),
                })
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let context = Context::open(roots.clone(), &rig.home, &rig.project)?;
        let clock = SystemClock;
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(clock.mono_now(), 30)?;
        let mut document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "graph_id": "behind", "nodes": [
                {"id":"one","prompt":"one","access":"read_only","route":{"adapter":"fixture","model":"fixture/model"}}
            ]
        }))?;
        graph::patch::submission(
            &mut document,
            "submit:behind",
            &context.config.graph.limits,
            context.port_table.worktree_layout.clone(),
        )?;
        let project = context.identity.project;
        let attempt = provenant_core::AttemptId::from_bytes([7; 16]);
        let mut journal = graph::FileJournal::open(
            &roots.state,
            project,
            &document.graph_id,
            budget,
            &cancel,
            &clock,
        )?;
        journal.bind(graph::GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.clone(),
            document: document.clone(),
        })?;
        graph::advance_with_budget(
            &document,
            &mut Launched(
                context.identity.inbox.actor,
                format!("{}/{attempt}", context.identity.host),
            ),
            &mut journal,
            &Default::default(),
            &Default::default(),
        )?;
        drop(journal);
        let checkpoint = graph::FileJournal::read_checkpoint(&roots.state, project, "behind")?
            .ok_or("checkpoint")?;
        let local = context.identity.host;
        let now = clock.wall_now()?;

        // A running lane is a pure snapshot: the run store is asked, and says no.
        let mut asked = Vec::new();
        assert_eq!(
            read_wake_scope(&checkpoint, local, now, |id| {
                asked.push(id);
                false
            }),
            None
        );
        assert_eq!(asked, [attempt]);
        // The run store has settled the attempt and the graph has not followed.
        assert_eq!(
            read_wake_scope(&checkpoint, local, now, |_| true),
            Some(WakeScope::Local)
        );
        // A running lane is also read when its checkpoint has an elapsed timer.
        let mut timed = checkpoint.clone();
        timed.wake_at = Some(now);
        assert_eq!(
            read_wake_scope(&timed, local, now, |_| false),
            Some(WakeScope::Local)
        );
        timed.cancelled = true;
        assert_eq!(read_wake_scope(&timed, local, now, |_| false), None);
        // An attempt on another host is read by waking, and needs no run store.
        let other = provenant_core::HostId::from_bytes([2; 16]);
        assert_eq!(
            read_wake_scope(&checkpoint, other, now, |_| panic!(
                "a peer's run store is not read"
            )),
            Some(WakeScope::Peer)
        );
        // A graph with nothing unsettled is never woken.
        let mut settled = checkpoint;
        for node in &mut settled.nodes {
            node.state = graph::NodeState::Succeeded;
        }
        assert_eq!(read_wake_scope(&settled, local, now, |_| true), None);
        Ok(())
    }

    // The read gate: a read verb, and a lane's wake, stop at the recorded state, so a graph whose
    // running lane the run store still shows live is left alone. A wait or the tick does not
    // stop there. The graph's worktree is gone so that a wake that gets past the gate ends at a
    // typed refusal instead of advancing anything.
    // Spec: docs/specs/agent-native.md#31-who-advances-a-graph
    #[test]
    fn a_read_wake_stops_at_the_recorded_state_and_a_waiting_one_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::progress::{WakeOutcome, WakeReason};
        use super::unified::graph_wait::{WakeScope, lane_wake_scope, wake_graph_for_reader};
        use provenant_fabric_runtime::graph::{self, GraphJournal};

        struct Launched(provenant_core::ActorId, String);
        impl graph::AttemptOwner for Launched {
            type Error = std::convert::Infallible;
            fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
                provenant_config::PortTable::builtin().worktree_layout
            }
            fn actor(&self) -> String {
                self.0.to_string()
            }
            fn observe_or_start(
                &mut self,
                _: &graph::AttemptKey,
                _: graph::NodeInput<'_>,
                _: &graph::GraphRoute,
                _: graph::AccessMode,
                _: Option<&str>,
                _: graph::Replay<'_>,
            ) -> Result<graph::AttemptObservation, Self::Error> {
                Ok(graph::AttemptObservation::Pending {
                    attempt_ref: Some(self.1.clone()),
                })
            }
        }
        struct Free;
        impl WorkerObserver for Free {
            fn observe_roots(
                &self,
                roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy>
            {
                roots
                    .iter()
                    .cloned()
                    .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
                    .collect()
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &Free,
        };
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        let mut document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "graph_id": "gated", "nodes": [
                {"id":"one","prompt":"one","access":"read_only","route":{"adapter":"fixture","model":"fixture/model"}}
            ]
        }))?;
        graph::patch::submission(
            &mut document,
            "submit:gated",
            &factory.context.config.graph.limits,
            factory.context.port_table.worktree_layout.clone(),
        )?;
        let project = factory.context.identity.project;
        let attempt = provenant_core::AttemptId::from_bytes([7; 16]);
        let mut journal = graph::FileJournal::open(
            &roots.state,
            project,
            &document.graph_id,
            budget,
            &cancel,
            &factory.clock,
        )?;
        journal.bind(graph::GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.join("gone"),
            document: document.clone(),
        })?;
        graph::advance_with_budget(
            &document,
            &mut Launched(
                factory.context.identity.inbox.actor,
                format!("{}/{attempt}", factory.context.identity.host),
            ),
            &mut journal,
            &Default::default(),
            &Default::default(),
        )?;
        drop(journal);
        let wake = |reason| wake_graph_for_reader(&factory, "gated", reason, budget, &cancel);
        for reason in [
            WakeReason::Status,
            WakeReason::Output,
            WakeReason::Result,
            WakeReason::Lane,
        ] {
            assert_eq!(wake(reason), WakeOutcome::Idle, "{reason:?}");
        }
        for reason in [
            WakeReason::Wait,
            WakeReason::Tick,
            WakeReason::InlineRun,
            WakeReason::PullRequest,
        ] {
            assert_eq!(
                wake(reason),
                WakeOutcome::Skipped {
                    code: "WAKE_CONTEXT_UNAVAILABLE".into()
                },
                "{reason:?}"
            );
        }
        // A lane's wake takes the same gate for a graph and none for another subject.
        let graph_subject = provenant_records::progress::WakeSubjectRef::Graph {
            project,
            id: "gated".into(),
        };
        let queue_subject = provenant_records::progress::WakeSubjectRef::QueueItem {
            project,
            queue: "q".into(),
            item: "i".into(),
        };
        assert_eq!(
            lane_wake_scope(&factory.context, &factory.clock, &cancel, &graph_subject),
            None
        );
        assert_eq!(
            lane_wake_scope(&factory.context, &factory.clock, &cancel, &queue_subject),
            Some(WakeScope::Local)
        );
        Ok(())
    }

    #[test]
    fn writer_contention_is_typed_separately_from_permanent_refusals() {
        let lock = |path: &str| {
            WorktreeError::Filesystem(FsError::LockTimeout {
                path: PathBuf::from(path),
                timeout: Duration::from_secs(5),
            })
        };
        let registry_holder = provenant_core::AttemptId::from_bytes([8; 16]);
        assert!(matches!(
            graph_writer_initialisation_error(
                "head",
                WorktreeError::RegistryLockTimeout {
                    holder: Some(registry_holder)
                }
            ),
            FacadeError::WriterLockBusy { holder: Some(actual) } if actual == registry_holder
        ));
        assert!(matches!(
            graph_writer_initialisation_error("head", WorktreeError::LockBusy),
            FacadeError::WriterBusy { holder: None }
        ));
        assert!(matches!(
            graph_writer_initialisation_error("head", WorktreeError::UnknownWriter),
            FacadeError::WriterUnknown
        ));
        let holder = provenant_core::AttemptId::from_bytes([7; 16]);
        assert!(
            matches!(graph_writer_initialisation_error("head", WorktreeError::WriterBusy { holder: Some(holder) }), FacadeError::WriterBusy { holder: Some(actual) } if actual == holder)
        );
        let error = graph_writer_initialisation_error(
            "head",
            WorktreeError::UnknownOccupancy {
                path: "/lane".into(),
                detail: "retained fence".into(),
            },
        );
        assert!(
            matches!(error, FacadeError::DispatchRefused { reason, .. } if reason.contains("/lane") && reason.contains("retained fence"))
        );
        for error in [
            lock("writer.lock"),
            WorktreeError::LiveWriter,
            WorktreeError::Dirty(String::new()),
        ] {
            assert!(matches!(
                graph_writer_initialisation_error("head", error),
                FacadeError::DispatchRefused { .. }
            ));
        }
    }

    #[derive(Default)]
    struct MockWriterOwner {
        errors: std::collections::VecDeque<WorktreeError>,
        calls: usize,
        now: Option<provenant_core::WallTime>,
        admission_seconds: Option<u64>,
    }

    impl provenant_fabric_runtime::graph::AttemptOwner for MockWriterOwner {
        type Error = FacadeError;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }

        fn actor(&self) -> String {
            "fixture".to_string()
        }

        fn wall_now(&self) -> Option<provenant_core::WallTime> {
            self.now
        }

        fn admission_timeout_seconds(&self) -> Option<u64> {
            Some(self.admission_seconds.unwrap_or(3600))
        }

        fn launch_retry_policy(&self) -> provenant_fabric_runtime::graph::LaunchRetryPolicy {
            provenant_fabric_runtime::graph::LaunchRetryPolicy {
                limit: 20,
                ..Default::default()
            }
        }

        fn observe_or_start(
            &mut self,
            _key: &provenant_fabric_runtime::graph::AttemptKey,
            _node: provenant_fabric_runtime::graph::NodeInput<'_>,
            _route: &provenant_fabric_runtime::graph::GraphRoute,
            _access: provenant_fabric_runtime::graph::AccessMode,
            _worktree: Option<&str>,
            _replay: provenant_fabric_runtime::graph::Replay<'_>,
        ) -> Result<provenant_fabric_runtime::graph::AttemptObservation, FacadeError> {
            self.calls += 1;
            if let Some(err) = self.errors.pop_front() {
                Err(graph_writer_initialisation_error("HEAD", err))
            } else {
                Ok(
                    provenant_fabric_runtime::graph::AttemptObservation::Terminal {
                        attempt_ref: None,
                        settlement_class: Some(provenant_records::run::SettlementClass::Completed),
                        outcome: provenant_fabric_runtime::graph::GraphAttemptOutcome::Succeeded,
                        launched: true,
                        result: None,
                        result_warning: None,
                        result_path: None,
                        branch: None,
                        commit: None,
                        stop: None,
                        cause: None,
                    },
                )
            }
        }
    }

    #[derive(Default)]
    struct MemoryJournal(Option<provenant_fabric_runtime::graph::GraphCheckpoint>);

    impl provenant_fabric_runtime::graph::GraphJournal for MemoryJournal {
        type Error = std::convert::Infallible;

        fn load(
            &mut self,
            _graph_id: &str,
        ) -> Result<Option<provenant_fabric_runtime::graph::GraphCheckpoint>, Self::Error> {
            Ok(self.0.clone())
        }
        fn save(
            &mut self,
            checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
        ) -> Result<(), Self::Error> {
            self.0 = Some(checkpoint.clone());
            Ok(())
        }
    }

    fn advance<
        R: provenant_fabric_runtime::graph::AttemptOwner,
        J: provenant_fabric_runtime::graph::GraphJournal,
    >(
        document: &provenant_fabric_runtime::graph::GraphDocument,
        owner: &mut R,
        journal: &mut J,
    ) -> Result<
        provenant_fabric_runtime::graph::GraphRun,
        provenant_fabric_runtime::graph::GraphError<R::Error, J::Error>,
    > {
        provenant_fabric_runtime::graph::advance_with_budget(
            document,
            owner,
            journal,
            &provenant_fabric_runtime::config::GraphLimits::default(),
            &provenant_fabric_runtime::config::GraphBudget::default(),
        )
    }

    #[test]
    fn graph_writer_launch_retries_lock_timeout_and_runs_not_blocked() {
        use provenant_fabric_runtime::graph::{GraphDocument, NodeState};
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "graph_id": "test-writer-lock",
            "nodes": [{
                "id": "writer-node",
                "role": "plan",
                "access": "worktree_write",
                "worktree": "lane",
                "prompt": "write code",
                "route": {
                    "adapter": "mock",
                    "model": "mock-model"
                }
            }]
        }))
        .unwrap();

        let lock_timeout = WorktreeError::RegistryLockTimeout { holder: None };

        let mut owner = MockWriterOwner {
            errors: std::collections::VecDeque::from([lock_timeout]),
            calls: 0,
            now: Some(provenant_core::WallTime::from_micros(0).unwrap()),
            admission_seconds: None,
        };
        let mut journal = MemoryJournal::default();

        // First advance: launch encounters a held writer lock.
        let first = advance(&document, &mut owner, &mut journal).unwrap();
        // The node must be retryable Running, NOT Blocked!
        assert_eq!(first.checkpoint.nodes[0].state, NodeState::Running);
        let retry = first.checkpoint.nodes[0]
            .launch_retry
            .as_ref()
            .expect("launch retry must be recorded");
        assert_eq!(retry.failures, 1);
        assert!(retry.deadline.is_some());
        assert!(retry.wake_at.is_some());

        // Advance at wake_at: lock has freed, node runs and completes
        owner.now = retry.wake_at;
        let second = advance(&document, &mut owner, &mut journal).unwrap();
        assert_eq!(second.checkpoint.nodes[0].state, NodeState::Succeeded);
        assert_eq!(owner.calls, 2);
    }

    #[test]
    fn native_timeout_rereads_local_state_only_for_launch_retry() {
        use crate::status_wait::ObservationWake;
        assert!(super::interface::observation::graph_wait_needs_refresh(
            ObservationWake::NativeTimeout,
            true,
        ));
        assert!(!super::interface::observation::graph_wait_needs_refresh(
            ObservationWake::NativeTimeout,
            false,
        ));
        assert!(super::interface::observation::graph_wait_needs_refresh(
            ObservationWake::Changed,
            false,
        ));
        assert!(super::interface::observation::graph_wait_needs_refresh(
            ObservationWake::PacedFallback,
            false,
        ));
        assert!(!super::interface::observation::graph_wait_needs_refresh(
            ObservationWake::Cancelled,
            true,
        ));
    }

    #[test]
    fn remote_fallback_deadline_survives_local_graph_events() {
        assert_eq!(
            super::interface::observation::next_remote_deadline(Some(500), true, false, 450, 100),
            Some(500),
        );
        assert_eq!(
            super::interface::observation::next_remote_deadline(Some(500), true, true, 550, 100),
            Some(650),
        );
        assert_eq!(
            super::interface::observation::next_remote_deadline(Some(500), false, false, 550, 100),
            None,
        );
    }

    #[test]
    fn submission_wait_observes_writer_admission_with_a_fake_clock() {
        use provenant_core::{Clock, MonoTime, TestClock, WallTime};
        use provenant_fabric_runtime::graph::{GraphDocument, NodeState};
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"cli-wait-lock","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        for scenario in ["release", "held", "live"] {
            let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
            let cancel = CancelToken::new();
            let admission_seconds = 30;
            let budget = WaitBudget::cli(clock.mono_now(), admission_seconds + 1).unwrap();
            let errors = match scenario {
                "release" => {
                    std::iter::repeat_with(|| WorktreeError::RegistryLockTimeout { holder: None })
                        .take(2)
                        .collect()
                }
                "held" => {
                    std::iter::repeat_with(|| WorktreeError::RegistryLockTimeout { holder: None })
                        .take(10)
                        .collect()
                }
                _ => vec![WorktreeError::LiveWriter],
            };
            let mut owner = MockWriterOwner {
                errors: errors.into(),
                calls: 0,
                now: Some(clock.wall_now().unwrap()),
                admission_seconds: Some(admission_seconds),
            };
            let mut journal = MemoryJournal::default();
            let first = advance(&document, &mut owner, &mut journal).unwrap();
            let mut observation = crate::status_wait::LocalObservation::paced(
                provenant_cli::wait::LocalCadence::compiled(std::time::Duration::from_millis(250)),
                "test event source unavailable",
            );
            let (waited, _observation, _remote_read_allowed) = super::interface::wait_submission(
                first,
                budget,
                &clock,
                &cancel,
                &mut observation,
                None,
                |_| {
                    owner.now = Some(clock.wall_now().unwrap());
                    Ok(advance(&document, &mut owner, &mut journal).unwrap())
                },
                |run| Ok(run.clone()),
            )
            .unwrap();
            let node = &waited.checkpoint.nodes[0];
            match scenario {
                "release" => assert_eq!(node.state, NodeState::Succeeded),
                "held" => {
                    assert_eq!(node.state, NodeState::Blocked);
                    assert_eq!(node.advance_owner_code.as_deref(), Some("writer_lock_busy"));
                }
                _ => assert_eq!(node.state, NodeState::Blocked),
            }
        }
    }

    #[test]
    fn submission_wait_refreshes_peer_state_on_configured_deadlines() {
        use provenant_core::{Clock, MonoTime, TestClock, WallTime};
        use provenant_fabric_runtime::graph::{AttemptState, GraphDocument, GraphStatus};
        use std::cell::Cell;
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"cli-wait-peer-deadline","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        let mut owner = MockWriterOwner::default();
        let mut journal = MemoryJournal::default();
        let mut pending = advance(&document, &mut owner, &mut journal).unwrap();
        pending.status = GraphStatus::Pending;
        let attempt = &mut pending.checkpoint.nodes[0].attempts[0];
        attempt.state = AttemptState::Starting;
        attempt.outcome = None;
        let local_host = provenant_core::HostId::from_bytes([1; 16]);
        let remote_host = provenant_core::HostId::from_bytes([2; 16]);
        attempt.attempt_ref = Some(format!("{remote_host}/attempt"));
        journal.0 = Some(pending.checkpoint.clone());

        let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(clock.mono_now(), 1).unwrap();
        let mut observation = crate::status_wait::LocalObservation::paced(
            provenant_cli::wait::LocalCadence::compiled(std::time::Duration::from_millis(20)),
            "fixture event source unavailable",
        );
        let remote_reads = Cell::new(0);
        let pending_again = pending.clone();
        let (_, _, _) = super::interface::wait_submission(
            pending,
            budget,
            &clock,
            &cancel,
            &mut observation,
            Some(local_host),
            |_| Ok(pending_again.clone()),
            |run| {
                remote_reads.set(remote_reads.get() + 1);
                Ok(run.clone())
            },
        )
        .unwrap();
        assert!(remote_reads.get() >= 2);
    }

    #[test]
    fn submission_wait_settles_after_earlier_remote_reading_errors() {
        use provenant_core::{Clock, MonoTime, TestClock, WallTime};
        use provenant_fabric_runtime::graph::{
            AttemptState, GraphDocument, GraphStatus, NodeState,
        };
        use std::cell::Cell;
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"cli-wait-recovery","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        let mut owner = MockWriterOwner::default();
        let mut journal = MemoryJournal::default();
        let completed = advance(&document, &mut owner, &mut journal).unwrap();
        let mut pending = completed.clone();
        pending.status = GraphStatus::Pending;
        pending.checkpoint.nodes[0].state = NodeState::Running;
        let attempt = &mut pending.checkpoint.nodes[0].attempts[0];
        attempt.state = AttemptState::Starting;
        attempt.outcome = None;
        let local_host = provenant_core::HostId::from_bytes([1; 16]);
        let remote_host = provenant_core::HostId::from_bytes([2; 16]);
        attempt.attempt_ref = Some(format!("{remote_host}/attempt"));

        let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(clock.mono_now(), 1).unwrap();
        let mut observation = crate::status_wait::LocalObservation::paced(
            provenant_cli::wait::LocalCadence::compiled(std::time::Duration::from_millis(20)),
            "fixture event source unavailable",
        );
        let reads = Cell::new(0);
        let advancements = Cell::new(0);
        let pending_again = pending.clone();
        let (waited, _, _) = super::interface::wait_submission(
            pending,
            budget,
            &clock,
            &cancel,
            &mut observation,
            Some(local_host),
            |_| Ok(pending_again.clone()),
            |run| {
                assert!(
                    run.checkpoint
                        .nodes
                        .iter()
                        .any(|node| !node.state.settled())
                );
                let call = reads.get() + 1;
                reads.set(call);
                match call {
                    1 => Err(FacadeError::HomeUnavailable),
                    2 => Err(FacadeError::Busy),
                    _ => {
                        advancements.set(advancements.get() + 1);
                        advance(&document, &mut owner, &mut journal)
                            .map_err(|_| FacadeError::StateCorrupt)
                    }
                }
            },
        )
        .unwrap();
        assert_eq!(waited.status, GraphStatus::Complete);
        assert!(reads.get() >= 3);
        assert_eq!(advancements.get(), 1);
        // A later successful reading clears the failures that preceded it.
        assert_eq!(waited.advance_note.as_deref(), None);
    }

    #[test]
    fn submission_wait_survives_n_unavailable_readings_then_settles() {
        use provenant_core::{Clock, MonoTime, TestClock, WallTime};
        use provenant_fabric_runtime::graph::{
            AttemptState, GraphDocument, GraphStatus, NodeState,
        };
        use std::cell::Cell;
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"cli-wait-outage","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        let mut owner = MockWriterOwner::default();
        let mut journal = MemoryJournal::default();
        let completed = advance(&document, &mut owner, &mut journal).unwrap();
        let mut pending = completed.clone();
        pending.status = GraphStatus::Pending;
        pending.checkpoint.nodes[0].state = NodeState::Running;
        let attempt = &mut pending.checkpoint.nodes[0].attempts[0];
        attempt.state = AttemptState::Starting;
        attempt.outcome = None;
        let local_host = provenant_core::HostId::from_bytes([1; 16]);
        let remote_host = provenant_core::HostId::from_bytes([2; 16]);
        attempt.attempt_ref = Some(format!("{remote_host}/attempt"));
        journal.0 = Some(pending.checkpoint.clone());

        let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(clock.mono_now(), 1).unwrap();
        let mut observation = crate::status_wait::LocalObservation::paced(
            provenant_cli::wait::LocalCadence::compiled(std::time::Duration::from_millis(20)),
            "fixture event source unavailable",
        );
        let reads = Cell::new(0);
        let advancements = Cell::new(0);
        let pending_again = pending.clone();
        let (waited, _, _) = super::interface::wait_submission(
            pending,
            budget,
            &clock,
            &cancel,
            &mut observation,
            Some(local_host),
            |_| Ok(pending_again.clone()),
            |run| {
                assert!(
                    run.checkpoint
                        .nodes
                        .iter()
                        .any(|node| !node.state.settled())
                );
                let call = reads.get() + 1;
                reads.set(call);
                if call <= 4 {
                    Err(FacadeError::HomeUnavailable)
                } else {
                    {
                        advancements.set(advancements.get() + 1);
                        advance(&document, &mut owner, &mut journal)
                            .map_err(|_| FacadeError::StateCorrupt)
                    }
                }
            },
        )
        .unwrap();
        assert_eq!(waited.status, GraphStatus::Complete);
        assert!(reads.get() >= 5);
        assert_eq!(advancements.get(), 1);
    }

    // Spec: docs/specs/cli.md#graph-wait-recovery. The plain `wait` reader must
    // re-drive the journal-locked advance on a terminal remote reading; a tick
    // alone cannot settle this graph within the wait's budget.
    #[test]
    fn a_terminal_remote_reading_settles_the_wait_without_a_tick()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_core::HostId;
        use provenant_fabric_runtime::graph::{
            AttemptState, GraphDocument, GraphStatus, NodeState,
        };
        use std::cell::Cell;

        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"wait-remote-terminal","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))?;
        let mut owner = MockWriterOwner::default();
        let mut journal = MemoryJournal::default();
        let settled = advance(&document, &mut owner, &mut journal)?;

        let mut pending = settled.clone();
        pending.status = GraphStatus::Pending;
        pending.checkpoint.nodes[0].state = NodeState::Running;
        let attempt = &mut pending.checkpoint.nodes[0].attempts[0];
        attempt.state = AttemptState::Starting;
        attempt.outcome = None;
        let local_host = HostId::from_bytes([1; 16]);
        let remote_host = HostId::from_bytes([2; 16]);
        attempt.attempt_ref = Some(format!("{remote_host}/attempt"));

        let target = super::unified::GraphTarget {
            graph: pending.checkpoint.graph_id.clone(),
            node: None,
            attempt: None,
        };
        let mut rows = super::unified::status_rows(&pending, &target);
        // The peer reading reported a finished attempt while this host's
        // checkpoint still holds an unsettled node.
        for row in rows.iter_mut().filter(|row| row["kind"] == "attempt") {
            row["state"] = serde_json::json!("terminal");
            row["outcome"] = serde_json::json!("succeeded");
        }

        let advances = Cell::new(0);
        let recovered = super::unified::recover_after_remote_terminal(
            &pending,
            &target,
            &mut rows,
            local_host,
            None,
            || {
                advances.set(advances.get() + 1);
                Ok(settled.clone())
            },
        )?;
        assert!(
            recovered,
            "a terminal remote reading must re-drive the advance"
        );
        assert_eq!(advances.get(), 1, "one terminal reading advances once");
        assert_eq!(
            rows.first().and_then(|row| row["state"].as_str()),
            Some("complete"),
            "the wait's next reading now settles the graph"
        );

        // No terminal remote attempt: the reader stays a reader and never
        // takes the journal-locked advance path.
        let mut local_rows = super::unified::status_rows(&pending, &target);
        let untouched = super::unified::recover_after_remote_terminal(
            &pending,
            &target,
            &mut local_rows,
            remote_host,
            None,
            || {
                advances.set(advances.get() + 1);
                Ok(settled.clone())
            },
        )?;
        assert!(!untouched);
        assert_eq!(advances.get(), 1);
        Ok(())
    }

    #[test]
    fn submission_wait_names_last_remote_error_at_budget_end() {
        use provenant_core::{Clock, MonoTime, TestClock, WallTime};
        use provenant_fabric_runtime::graph::{AttemptState, GraphDocument, GraphStatus};
        use std::cell::Cell;
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"cli-wait-last-error","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        let mut owner = MockWriterOwner::default();
        let mut journal = MemoryJournal::default();
        let completed = advance(&document, &mut owner, &mut journal).unwrap();
        let mut pending = completed.clone();
        pending.status = GraphStatus::Pending;
        let attempt = &mut pending.checkpoint.nodes[0].attempts[0];
        attempt.state = AttemptState::Starting;
        attempt.outcome = None;
        let local_host = provenant_core::HostId::from_bytes([1; 16]);
        let remote_host = provenant_core::HostId::from_bytes([2; 16]);
        attempt.attempt_ref = Some(format!("{remote_host}/attempt"));

        let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(clock.mono_now(), 1).unwrap();
        let mut observation = crate::status_wait::LocalObservation::paced(
            provenant_cli::wait::LocalCadence::compiled(std::time::Duration::from_millis(20)),
            "fixture event source unavailable",
        );
        let errors = [
            FacadeError::HomeUnavailable,
            FacadeError::Busy,
            FacadeError::OwnerUnavailable,
        ];
        let reads = Cell::new(0);
        let pending_again = pending.clone();
        let (waited, _, _) = super::interface::wait_submission(
            pending,
            budget,
            &clock,
            &cancel,
            &mut observation,
            Some(local_host),
            |_| Ok(pending_again.clone()),
            |_| {
                let index = reads.get().min(errors.len() - 1);
                reads.set(reads.get() + 1);
                Err(errors[index].clone())
            },
        )
        .unwrap();
        assert!(reads.get() >= errors.len());
        assert_eq!(
            waited.advance_note.as_deref(),
            Some("run execution owner is unavailable")
        );
        let output = serde_json::to_value(&waited).unwrap();
        assert_eq!(output["advance_note"], "run execution owner is unavailable");
        assert!(output.get("advance_error").is_none());
    }

    #[test]
    fn submission_wait_keeps_peer_source_in_report_after_settlement() {
        use provenant_core::{Clock, MonoTime, TestClock, WallTime};
        use provenant_fabric_runtime::graph::{AttemptState, GraphDocument, GraphStatus};
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"cli-wait-peer","nodes":[{
                "id":"writer","access":"worktree_write","worktree":"lane",
                "prompt":"write code","route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        let mut owner = MockWriterOwner::default();
        let mut journal = MemoryJournal::default();
        let completed = advance(&document, &mut owner, &mut journal).unwrap();
        let mut pending = completed.clone();
        pending.status = GraphStatus::Pending;
        let attempt = &mut pending.checkpoint.nodes[0].attempts[0];
        attempt.state = AttemptState::Starting;
        attempt.outcome = None;
        let local_host = provenant_core::HostId::from_bytes([1; 16]);
        let remote_host = provenant_core::HostId::from_bytes([2; 16]);
        attempt.attempt_ref = Some(format!("{remote_host}/attempt"));

        let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(clock.mono_now(), 1).unwrap();
        let mut observation = crate::status_wait::LocalObservation::paced(
            provenant_cli::wait::LocalCadence::compiled(std::time::Duration::from_millis(500)),
            "fixture event source unavailable",
        );
        let (settled, observation, _remote_read_allowed) = super::interface::wait_submission(
            pending,
            budget,
            &clock,
            &cancel,
            &mut observation,
            Some(local_host),
            |_| Ok(completed.clone()),
            |run| Ok(run.clone()),
        )
        .unwrap();
        assert_eq!(settled.status, GraphStatus::Complete);
        assert!(observation.contains("peer/relay or unrepresented rows reread every 500 ms"));
    }

    #[test]
    fn real_graph_writer_waits_for_registry_lock_and_launches()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_confinement::worktrees::{self, Occupancy, WorkerObserver, WorktreeCreate};
        use provenant_fabric_runtime::graph::{self, NodeState};
        use provenant_os::fs::{Directory, LockMode};
        if super::peer_tests::host_test(
            "fabric::graph_writer_admission_tests::real_graph_writer_waits_for_registry_lock_and_launches",
        )? {
            return Ok(());
        }
        struct Free;
        impl WorkerObserver for Free {
            fn observe_roots(
                &self,
                roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, Occupancy> {
                roots
                    .iter()
                    .cloned()
                    .map(|root| (root, Occupancy::Available))
                    .collect()
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let git = provenant_os::git::git_executable().ok_or("git")?;
        for args in [
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
            vec!["commit", "--allow-empty", "-qm", "base"],
        ] {
            assert_eq!(
                crate::worktree_tests::support::code(&rig.execute(&git, &args, None)?),
                0
            );
        }
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &Free,
        };
        let cancel = CancelToken::new();
        let (info1, info2) = worktrees::with_context(
            &roots,
            &rig.home,
            &rig.project,
            &factory.clock,
            &cancel,
            |ctx| {
                let info1 = worktrees::create(
                    &worktrees::WorktreeContext {
                        workers: &Free,
                        ..*ctx
                    },
                    WorktreeCreate {
                        branch: "graph-lane-1".into(),
                        base: Some("HEAD".into()),
                    },
                    &cancel,
                )?;
                let info2 = worktrees::create(
                    &worktrees::WorktreeContext {
                        workers: &Free,
                        ..*ctx
                    },
                    WorktreeCreate {
                        branch: "graph-lane-2".into(),
                        base: Some("HEAD".into()),
                    },
                    &cancel,
                )?;
                Ok((info1, info2))
            },
        )?;
        let document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1, "graph_id":"real-graph-lock", "nodes":[
                {
                    "id":"writer-1", "role":"plan", "access":"worktree_write", "worktree":info1.path,
                    "source":{"type":"commit", "commit":info1.head.to_string()}, "prompt":"write code 1",
                    "route":{"adapter":"fixture", "model":"fixture/model"}
                },
                {
                    "id":"writer-2", "role":"plan", "access":"worktree_write", "worktree":info2.path,
                    "source":{"type":"commit", "commit":info2.head.to_string()}, "prompt":"write code 2",
                    "route":{"adapter":"fixture", "model":"fixture/model"}
                }
            ]
        }))?;
        let budget = WaitBudget::cli(factory.clock.mono_now(), 1)?;
        let mut owner = BoundGraphOwner {
            writer_launch_budget: None,
            admission_timeout: None,
            launch_warnings: Vec::new(),
            repo_facts: Default::default(),
            factory: &factory,
            integration_base: None,
            integration_branch: None,
            network: None,
            capability_overrides: Default::default(),
            exclude: Vec::new(),
            budget,
            cancel: &cancel,
            prices: None,
            tick: false,
        };
        let mut journal = MemoryJournal::default();
        let submitted = provenant_cli::run::with_deferred_provider_launch(|| {
            advance(&document, &mut owner, &mut journal)
        })?;
        assert_eq!(submitted.checkpoint.nodes[0].state, NodeState::Running);
        assert!(submitted.checkpoint.nodes[0].launch_retry.is_none());
        assert!(
            submitted.checkpoint.nodes[0].attempts[0]
                .attempt_ref
                .is_some(),
            "first distinct-branch writer launches immediately without waiting"
        );
        assert_eq!(submitted.checkpoint.nodes[1].state, NodeState::Running);
        assert!(submitted.checkpoint.nodes[1].launch_retry.is_none());
        assert!(
            submitted.checkpoint.nodes[1].attempts[0]
                .attempt_ref
                .is_some(),
            "second distinct-branch writer launches concurrently without repository lock waits"
        );
        Ok(())
    }

    #[test]
    fn graph_writer_launch_fails_closed_on_permanent_refusals() {
        use provenant_fabric_runtime::graph::{GraphDocument, NodeState};
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "graph_id": "test-writer-refusal",
            "nodes": [{
                "id": "writer-node",
                "role": "plan",
                "access": "worktree_write",
                "worktree": "lane",
                "prompt": "write code",
                "route": {
                    "adapter": "mock",
                    "model": "mock-model"
                }
            }]
        }))
        .unwrap();

        for non_transient in [
            WorktreeError::LiveWriter,
            WorktreeError::Dirty("file.txt".into()),
        ] {
            let mut owner = MockWriterOwner {
                errors: std::collections::VecDeque::from([non_transient]),
                calls: 0,
                now: Some(provenant_core::WallTime::from_micros(0).unwrap()),
                admission_seconds: None,
            };
            let mut journal = MemoryJournal::default();

            // Permanent refusal blocks the node immediately
            let result = advance(&document, &mut owner, &mut journal).unwrap();
            assert_eq!(result.checkpoint.nodes[0].state, NodeState::Blocked);
            assert!(result.checkpoint.nodes[0].launch_retry.is_none());
            assert_eq!(owner.calls, 1);
        }
    }

    #[test]
    fn writer_lock_deadline_retains_the_cause_in_cli_status() {
        use provenant_fabric_runtime::graph::{GraphDocument, NodeState};
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1, "graph_id":"lock-deadline", "nodes":[{
                "id":"writer", "access":"worktree_write", "worktree":"lane",
                "prompt":"write code", "route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        let mut owner = MockWriterOwner {
            errors: std::iter::repeat_with(|| WorktreeError::RegistryLockTimeout { holder: None })
                .take(8)
                .collect(),
            calls: 0,
            now: Some(provenant_core::WallTime::from_micros(0).unwrap()),
            admission_seconds: Some(60),
        };
        let mut journal = MemoryJournal::default();
        for seconds in [0, 5, 15, 35] {
            owner.now = Some(provenant_core::WallTime::from_micros(seconds * 1_000_000).unwrap());
            let pending = advance(&document, &mut owner, &mut journal).unwrap();
            assert_eq!(pending.checkpoint.nodes[0].state, NodeState::Running);
        }
        owner.now = Some(provenant_core::WallTime::from_micros(60_000_000).unwrap());
        let blocked = advance(&document, &mut owner, &mut journal).unwrap();
        assert_eq!(blocked.checkpoint.nodes[0].state, NodeState::Blocked);
        let target = super::unified::GraphTarget {
            graph: "lock-deadline".into(),
            node: None,
            attempt: None,
        };
        let rows = super::unified::status_rows(&blocked, &target);
        let node = rows.iter().find(|row| row["kind"] == "node").unwrap();
        assert_eq!(node["cause_code"], "writer_lock_busy");
        assert!(node["next"].as_str().unwrap().contains("writer lock"));
        assert_eq!(owner.calls, 4, "no new admission after the deadline");
    }

    #[test]
    fn invalid_fake_launch_reaches_human_and_machine_graph_status() {
        use provenant_fabric_runtime::coordination::facade::InvalidInputDetail;
        use provenant_fabric_runtime::graph::{
            AccessMode, AttemptKey, AttemptObservation, AttemptOwner, GraphDocument, GraphRoute,
            NodeInput, Replay,
        };
        struct Refuse(FacadeError);
        impl AttemptOwner for Refuse {
            type Error = FacadeError;
            fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
                provenant_config::PortTable::builtin().worktree_layout
            }
            fn actor(&self) -> String {
                "fixture".into()
            }
            fn wall_now(&self) -> Option<provenant_core::WallTime> {
                provenant_core::WallTime::from_micros(1).ok()
            }
            fn launch_retry_policy(&self) -> provenant_fabric_runtime::graph::LaunchRetryPolicy {
                provenant_fabric_runtime::graph::LaunchRetryPolicy {
                    limit: 0,
                    ..Default::default()
                }
            }
            fn observe_or_start(
                &mut self,
                _: &AttemptKey,
                _: NodeInput<'_>,
                _: &GraphRoute,
                _: AccessMode,
                _: Option<&str>,
                _: Replay<'_>,
            ) -> Result<AttemptObservation, FacadeError> {
                Err(self.0.clone())
            }
        }
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1,"graph_id":"invalid-fixture","nodes":[{
                "id":"one","access":"read_only","prompt":"fixture",
                "route":{"adapter":"mock","model":"mock-model"}
            }]
        }))
        .unwrap();
        for detail in [
            Some(InvalidInputDetail::FieldTooLarge {
                field: "task.prompt".into(),
                limit: 1_048_576,
            }),
            None,
        ] {
            let cause = FacadeError::InvalidInput { detail };
            let projection = cause.diagnostic();
            let run =
                advance(&document, &mut Refuse(cause), &mut MemoryJournal::default()).unwrap();
            let target = super::unified::GraphTarget {
                graph: "invalid-fixture".into(),
                node: None,
                attempt: None,
            };
            let rows = super::unified::status_rows(&run, &target);
            let machine = serde_json::to_string(&rows).unwrap();
            let human = super::unified::render_graph_status(&rows);
            for output in [&machine, &human] {
                assert!(output.contains(&projection.code), "{output}");
                assert!(
                    output.contains(projection.detail.as_deref().unwrap()),
                    "{output}"
                );
                assert!(
                    output.contains(projection.next.as_deref().unwrap()),
                    "{output}"
                );
            }
        }
        use provenant_fabric_runtime::coordination::facade::DispatchRefusalFact;
        use provenant_records::diagnostic::{
            Layer, PressureLevel, PressureThreshold, ResourceFact,
        };
        for cause in [
            FacadeError::DispatchRefused {
                fact: Some(DispatchRefusalFact::DirtyWriter {
                    paths: String::new(),
                }),
                disk: None,
                reason: "TOKEN_SENTINEL".into(),
            },
            FacadeError::ConfinementRefused {
                resource: Some(ResourceFact::MemoryPressure {
                    level: PressureLevel::Critical,
                    threshold: PressureThreshold::Critical,
                    origin: Layer::Host,
                }),
            },
            FacadeError::LaunchUnknown {
                detail: None,
                operation_id: provenant_core::OperationId::parse("dispatch-17").unwrap(),
            },
        ] {
            let projection = cause.diagnostic();
            let uncertain = matches!(cause, FacadeError::LaunchUnknown { .. });
            let run =
                advance(&document, &mut Refuse(cause), &mut MemoryJournal::default()).unwrap();
            let target = super::unified::GraphTarget {
                graph: "invalid-fixture".into(),
                node: None,
                attempt: None,
            };
            let rows = super::unified::status_rows(&run, &target);
            let node = rows.iter().find(|row| row["kind"] == "node").unwrap();
            let reason = node["reason"].as_str().unwrap();
            assert!(reason.contains(&projection.code));
            assert!(reason.contains(projection.next.as_deref().unwrap()));
            assert!(!reason.contains("TOKEN_SENTINEL"));
            if uncertain {
                assert!(reason.contains("dispatch-17"));
                assert!(!reason.contains("provenant retry"));
            }
        }
    }
    #[test]
    fn graph_holds_unregistered_account_preparation_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_confinement::worktrees::{Occupancy, WorkerObserver};
        use provenant_fabric_runtime::graph::{self, GraphJournal, NodeState};
        if super::peer_tests::host_test(
            "fabric::graph_writer_admission_tests::graph_holds_unregistered_account_preparation_failure",
        )? {
            return Ok(());
        }
        struct Free;
        impl WorkerObserver for Free {
            fn observe_roots(
                &self,
                roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, Occupancy> {
                roots
                    .iter()
                    .cloned()
                    .map(|root| (root, Occupancy::Available))
                    .collect()
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &Free,
        };
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        let project = factory.context.identity.project;
        let mut document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1, "graph_id":"refused-preparation", "nodes":[{
                "id":"worker", "prompt":"review the fixture", "access":"read_only",
                "routes":[{"adapter":"codex","model":"codex/gpt-6-luna","account":"unregistered-fixture"},{"adapter":"codex","model":"codex/gpt-6","account":"unregistered-fixture"}]
            }]
        }))?;
        // This is a newly compiled graph, rather than a legacy pending execution
        // that the graph cutover must drain before admitting new attempts.
        document.template_library = graph::TemplateLibrary::bundled().snapshot();
        let mut journal = graph::FileJournal::open(
            &roots.state,
            project,
            &document.graph_id,
            budget,
            &cancel,
            &factory.clock,
        )?;
        journal.bind(graph::GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.clone(),
            document: document.clone(),
        })?;
        let mut owner = BoundGraphOwner {
            writer_launch_budget: None,
            admission_timeout: None,
            launch_warnings: Vec::new(),
            repo_facts: Default::default(),
            factory: &factory,
            integration_base: None,
            integration_branch: None,
            network: None,
            capability_overrides: Default::default(),
            exclude: Vec::new(),
            budget,
            cancel: &cancel,
            prices: None,
            tick: false,
        };
        let first = advance(&document, &mut owner, &mut journal)?;
        let node = &first.checkpoint.nodes[0];
        assert_eq!(node.state, NodeState::Failed, "{node:?}");
        assert_eq!(node.advance_code.as_deref(), Some("unregistered_account"));
        assert_eq!(node.attempts.len(), 1);
        assert_eq!(node.attempts[0].key.route_index, 0);
        assert_eq!(
            node.attempts[0].stop,
            Some(provenant_records::StopCause::UnregisteredAccount)
        );
        assert!(node.launch_retry.is_none());
        // The graph seals dispatch intent before calling the owner. Provider
        // execution is proved separately by the durable run-lane record.
        assert!(
            node.attempts
                .iter()
                .all(|attempt| attempt.attempt_ref.is_some())
        );
        drop(journal);
        let saved = graph::FileJournal::read_checkpoint(&roots.state, project, &document.graph_id)?
            .ok_or("checkpoint")?;
        assert_eq!(saved.nodes[0].state, NodeState::Failed);
        assert_eq!(saved.nodes[0].advance_code, node.advance_code);
        let operation_id = graph_operation("graph-attempt-operation", &node.attempts[0].key)?;
        let binary = BinaryRunOwner {
            factory: &factory,
            allow_remote: true,
            actor: None,
            chair: None,
        };
        let session = binary.session(&cancel)?;
        let call = binary.call(&cancel);
        let operation = session
            .store
            .operation(&operation_id, &call)?
            .ok_or("durable operation")?;
        let run = session.store.record(
            session
                .store
                .operation_attempt(&operation.operation_id, &call)?,
            &call,
        )?;
        // start() skips this saved terminal attempt, so an identical replay
        // has an empty Started batch and still accepts its terminal target.
        let replayed = binary
            .with_edge(|edge| provenant_cli::run::launch(&session, run.attempt_id, edge, &call))?;
        assert!(replayed.is_empty());
        let replay_receipt =
            binary.receipt(&session, operation_id.clone(), &run, &replayed, &call)?;
        assert!(!replay_receipt.targets.is_empty());
        let lanes = session
            .service()
            .lanes(
                &provenant_run::LaneQuery {
                    targets: vec![run.attempt_id],
                    all: true,
                    limit: 100,
                    after: 0,
                    newest_first: false,
                    owner: None,
                    unseen_after: None,
                },
                &call,
            )?
            .lanes;
        assert!(durable_launch_refusal(&lanes).is_none());
        assert!(
            lanes
                .iter()
                .all(|lane| lane.provider_launched == Some(false))
        );
        for refusal_cause in [
            provenant_records::run::CauseKind::DiskFloor,
            provenant_records::run::CauseKind::DiskObservationUnavailable,
            provenant_records::run::CauseKind::RetainedWriterImport,
        ] {
            let mut refused = lanes[0].clone();
            if let provenant_records::run::AttemptState::Terminal { cause, .. } = &mut refused.state
            {
                *cause = Some(refusal_cause);
            }
            assert!(durable_launch_refusal(&[refused.clone()]).is_some());
            assert!(durable_launch_refusal(&[refused, lanes[0].clone()]).is_none());
        }
        let mut pacing = lanes[0].clone();
        pacing
            .skipped_routes
            .push(provenant_records::run::SkippedRoute {
                skipped_accounts: Vec::new(),
                extra: Default::default(),
                route: "codex/gpt-6-luna".into(),
                kind: provenant_records::run::SkipKind::Unavailable,
                plan_error: None,
                guard_boundary: None,
                guard_resource: None,
                confinement_guard: None,
                continuation_guard: None,
                cause: Some(provenant_records::RouteExclusionReason::PacingReserve),
                offer_mismatch: None,
                detail: "pacing reserve".into(),
            });
        pacing.skipped_routes[0].detail = "monthly policy=Pace source=configuration knob=domains.routing.pacing.monthly; window=thirty_day".into();
        pacing.skipped_routes[0]
            .skipped_accounts
            .push(provenant_records::SkippedAccount {
                extra: Default::default(),
                account: "Go account".into(),
                reason: provenant_records::RouteExclusionReason::PacingReserve,
            });
        assert!(durable_launch_refusal(&[pacing.clone()]).is_some());
        let refusal = launch_refusal(&[], std::slice::from_ref(&pacing)).ok_or("pacing refusal")?;
        let wire = serde_json::to_string(&refusal)?;
        for expected in [
            "codex/gpt-6-luna",
            "Go account",
            "window=thirty_day",
            "domains.routing.pacing.monthly",
            "source=configuration",
        ] {
            assert!(wire.contains(expected), "{wire}");
        }
        assert!(durable_launch_refusal(&[pacing, lanes[0].clone()]).is_none());
        // child_reason is a Preparation refusal even though its cause names
        // access policy. Persist that exact producer shape and replay it.
        let mut child_preparation = lanes[0].clone();
        if let provenant_records::run::AttemptState::Terminal { cause, .. } =
            &mut child_preparation.state
        {
            *cause = Some(provenant_records::run::CauseKind::AccessPolicyRefused);
        }
        assert!(durable_launch_refusal(&[child_preparation.clone()]).is_none());
        let mut launched_failure = lanes[0].clone();
        launched_failure.provider_launched = Some(true);
        if let provenant_records::run::AttemptState::Terminal { outcome, .. } =
            &mut launched_failure.state
        {
            *outcome = provenant_records::run::Outcome::Failed;
        }
        launched_failure.settlement_class = Some(provenant_records::run::SettlementClass::Failed);
        assert!(durable_launch_refusal(&[launched_failure.clone()]).is_none());
        assert!(durable_launch_refusal(&[lanes[0].clone(), launched_failure]).is_none());
        let attempt = lanes[0].attempt_id;
        let sealed = |sealed_cause: provenant_records::run::CauseKind| -> Result<provenant_run::AttemptRecord, Box<dyn std::error::Error>> {
            let mut lane = lanes[0].clone();
            if let provenant_records::run::AttemptState::Terminal { cause, .. } = &mut lane.state {
                *cause = Some(sealed_cause);
            }
            Ok(lane)
        };
        // First call and replay agree: typed refusal causes refuse with typed
        // text only; a Policy-kind refusal that settled as an ordinary
        // preparation failure is accepted in both.
        for kind in [
            provenant_run::RefusalKind::Policy,
            provenant_run::RefusalKind::PacingReserve,
            provenant_run::RefusalKind::RetainedImport {
                fence: provenant_supervisor::custody::PendingImport {
                    scope: provenant_records::custody::Scope {
                        attempt,
                        generation: lanes[0].generation,
                    },
                    fence: rig.project.join("reservation.json"),
                    lane: lanes[0].key.clone(),
                },
                worktree: rig.project.clone(),
            },
        ] {
            let started = [provenant_run::Started::Refused {
                attempt,
                reason: "HOST_DISK_ERROR_SENTINEL".into(),
                kind,
            }];
            let lane = sealed(provenant_records::run::CauseKind::DiskFloor)?;
            let first = launch_refusal(&started, std::slice::from_ref(&lane));
            let replay = launch_refusal(&[], &[lane]);
            let Some(FacadeError::DispatchRefused { reason, .. }) = first else {
                return Err("first call must refuse".into());
            };
            assert!(!reason.contains("HOST_DISK_ERROR_SENTINEL"), "{reason}");
            assert!(matches!(replay, Some(FacadeError::DispatchRefused { .. })));
            let ordinary = sealed(provenant_records::run::CauseKind::RouteResolutionRefused)?;
            assert!(launch_refusal(&started, std::slice::from_ref(&ordinary)).is_none());
            assert!(launch_refusal(&[], &[ordinary]).is_none());
        }
        // Retained custody refuses a mixed Blocked and Preparation batch too.
        let mixed_blocked = [
            provenant_run::Started::Blocked {
                attempt,
                error: "custody retained".into(),
            },
            provenant_run::Started::Refused {
                attempt: provenant_core::AttemptId::from_bytes([9; 16]),
                reason: "x".into(),
                kind: provenant_run::RefusalKind::Preparation,
            },
        ];
        assert!(matches!(
            launch_refusal(&mixed_blocked, &lanes),
            Some(FacadeError::DispatchRefused { .. })
        ));
        let blocked = [provenant_run::Started::Blocked {
            attempt,
            error: "custody retained".into(),
        }];
        assert!(matches!(
            binary.receipt(&session, operation_id.clone(), &run, &blocked, &call),
            Err(FacadeError::DispatchRefused { .. })
        ));
        let mixed = [
            provenant_run::Started::Refused {
                attempt,
                reason: "policy refused".into(),
                kind: provenant_run::RefusalKind::Policy,
            },
            provenant_run::Started::Launched(provenant_core::AttemptId::from_bytes([8; 16])),
        ];
        let receipt = binary.receipt(&session, operation_id.clone(), &run, &mixed, &call)?;
        assert_eq!(receipt.operation_id, operation_id);
        assert!(!receipt.targets.is_empty());
        // A blocked operation can precede terminal lane publication. Its
        // queued row alone must never turn a replay into an accepted receipt.
        let blocked_operation: provenant_core::OperationId = "blocked-replay-fixture".parse()?;
        let input: SubmitInput = serde_json::from_value(serde_json::json!({
            "op":"submit", "operation_id":blocked_operation,
            "task":{"prompt":"review the fixture", "access":"read_only", "context":{"graph_id":"blocked-replay-fixture","node_id":"inspect","attempt":1},
                "timeout_seconds":factory.context.config.limits.graph_timeout_seconds, "route":{
                "kind":"model", "provider":"codex", "model":"codex/gpt-6-luna"
            }}
        }))?;
        let mut queued_owner = BinaryRunOwner {
            factory: &factory,
            allow_remote: true,
            actor: None,
            chair: None,
        };
        let queued_receipt = provenant_cli::run::with_deferred_provider_launch(|| {
            queued_owner.submit_with_access(
                input,
                budget,
                &cancel,
                Default::default(),
                None,
                None,
                &Default::default(),
                Default::default(),
            )
        })?;
        assert!(!queued_receipt.targets.is_empty());
        let mut saved = session
            .store
            .operation(&blocked_operation, &call)?
            .ok_or("queued operation")?;
        let queued_attempt = session.store.operation_attempt(&blocked_operation, &call)?;
        let queued_run = session.store.record(queued_attempt, &call)?;
        saved.state = provenant_run::OperationState::Blocked;
        saved.blocked_reason = Some("fixture custody release pending".into());
        let database = rusqlite::Connection::open(roots.state.as_path().join("run.sqlite3"))?;
        database.execute(
            "UPDATE attempts SET operation_record=?1 WHERE id=?2",
            rusqlite::params![
                provenant_records::CanonicalV1::bytes(&saved)?.as_bytes(),
                queued_attempt.to_string()
            ],
        )?;
        assert!(matches!(
            binary.receipt(&session, blocked_operation, &queued_run, &[], &call),
            Err(FacadeError::DispatchRefused { .. })
        ));
        Ok(())
    }
}

#[cfg(test)]
mod graph_review_tests {
    #[test]
    fn review_identity_requires_read_only_and_recognises_behaviour()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{
            GraphNode, is_review_node, template::ReviewBehaviour,
        };
        for (role, reviews) in [
            (None, false),
            (Some("lens"), true),
            (Some("lens.correctness"), true),
            (Some("review.verify"), true),
            (Some("plan.review"), false),
        ] {
            for behaviour in [
                None,
                Some(ReviewBehaviour::Lens),
                Some(ReviewBehaviour::Verify),
                Some(ReviewBehaviour::Synthesis),
            ] {
                for access in ["read_only", "worktree_write"] {
                    let node: GraphNode = serde_json::from_value(serde_json::json!({
                        "id":"expanded--r0--lens", "access":access, "role":role,
                        "review_behaviour":behaviour, "prompt":"Review",
                        "route":{"alias":"senior"}
                    }))?;
                    let expected = access == "read_only" && (reviews || behaviour.is_some());
                    assert_eq!(
                        is_review_node(&node),
                        expected,
                        "{access} {role:?} {behaviour:?}"
                    );
                }
            }
        }
        Ok(())
    }

    /// A template review drops its role for its behaviour, and neither crosses
    /// a peer submit; the receiver's node keeps only the work context. The
    /// stamped review identity there makes it a review, so it derives the
    /// range in its own checkout (#4186).
    #[test]
    fn a_placed_node_keeps_the_stamped_review_identity_of_its_context()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{GraphNode, is_review_node};
        for (stamped, access, expected) in [
            (true, "read_only", true),
            (false, "read_only", false),
            (true, "worktree_write", false),
        ] {
            let node: GraphNode = serde_json::from_value(serde_json::json!({
                "id":"read", "access":access, "prompt":"Review",
                "route":{"alias":"senior"},
                "context":{"graph_id":"g", "node_id":"review", "review_launch":stamped}
            }))?;
            assert_eq!(is_review_node(&node), expected, "{stamped} {access}");
        }
        Ok(())
    }

    #[test]
    fn expanded_review_roles_include_lenses_verification_and_synthesis()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::{config::GraphLimits, graph::GraphDocument};
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "graph_id": "review-rows",
            "nodes": [{
                "id": "council", "kind": "composite", "access": "read_only",
                "composite": {
                    "nodes": [
                        {"id":"subject", "route":{"alias":"junior"}, "role":"plan.review", "access":"read_only", "prompt":"Frame"},
                        {"id":"lens", "route":{"alias":"junior"}, "role":"lens.correctness-spec", "access":"read_only", "prompt":"Review"},
                        {"id":"verify", "route":{"alias":"junior"}, "role":"review.verify", "access":"read_only", "prompt":"Verify"},
                        {"id":"synthesis", "route":{"alias":"junior"}, "role":"review.synthesis", "access":"read_only", "prompt":"Reconcile"},
                        {"id":"other", "route":{"alias":"junior"}, "role":"plan", "access":"read_only", "prompt":"Plan"},
                        {"id":"writer", "route":{"alias":"junior"}, "role":"review.verify", "access":"worktree_write", "worktree":"lane", "prompt":"Write"}
                    ],
                    "exports": [{"node":"synthesis","outputs":["result"]}]
                }
            }]
        }))?;
        let expanded = document.expanded(&GraphLimits::default())?;
        for suffix in ["lens", "verify", "synthesis"] {
            assert!(super::graph_review_node(
                &expanded,
                &format!("council--{suffix}")
            ));
        }
        for suffix in ["subject", "other", "writer"] {
            assert!(!super::graph_review_node(
                &expanded,
                &format!("council--{suffix}")
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(unused_imports, dead_code)] // The custom worktree driver compiles without a test harness.
mod graph_ask_inbox_tests {
    use super::*;
    use provenant_fabric_runtime::{
        graph::{AskFiling, AskLink, AskScope, LoopDecision, loop_ask},
        inbox::{InboxFilter, InboxInput, InboxResult, InboxService},
    };
    use provenant_records::inbox::{
        AnswerAction, AnswerDeliveryState, InteractionChannel, RequestState,
    };

    #[test]
    fn graph_owner_notification_is_non_blocking_and_replays_one_receipt()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let mut inputs = provenant_core::RootInputs::new(base.join("home"), base.join("assets"));
        inputs.state_dir = Some(base.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let host = provenant_core::HostId::from_bytes([1; 16]);
        let identity = Identity {
            project: provenant_core::ProjectId::from_bytes([2; 16]),
            host,
            inbox: provenant_fabric_runtime::identity::Address::new(host, "chair")?,
            client: "test".into(),
            cwd: provenant_records::AbsolutePath::new(&base)?,
            common_dir: provenant_records::AbsolutePath::new(&base)?,
            federation: None,
        };
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let service = InboxService::open(&roots.state, &identity, &clock, &cancel)?;
        let mut ask = loop_ask(
            "fixture",
            "principal.owner-notification",
            1,
            "chair-session",
        );
        ask.title = "Principal redesign".into();
        ask.body =
            "Delivery continues within approved scope: smallest slice and acceptance evidence"
                .into();
        let actor = identity.inbox.actor.to_string();
        let filing = AskFiling {
            graph_id: "fixture",
            instance_id: "instance-one",
            actor: &actor,
            ask: &ask,
        };
        let mut receipts = Vec::new();
        for _ in 0..2 {
            let input = graph_notification_input(&filing)?;
            input.validate()?;
            let InboxResult::Saved { receipt } = service.execute(input, &cancel)? else {
                return Err("missing notification receipt".into());
            };
            receipts.push(receipt.request_id);
        }
        assert_eq!(receipts[0], receipts[1]);
        let InboxResult::Item { item, .. } = service.execute(
            InboxInput::List {
                extra: Default::default(),
                id: Some(receipts[0]),
                session: None,
                state: InboxFilter::All,
                limit: 1,
                cursor: None,
            },
            &cancel,
        )?
        else {
            return Err("missing notification".into());
        };
        assert!(!item.request.request.blocking);
        assert_eq!(
            item.request.request.kind,
            provenant_records::inbox::RequestKind::Question
        );
        assert!(item.request.request.options.is_empty());
        assert_eq!(item.request.request.body, ask.body);
        Ok(())
    }

    #[test]
    fn graph_ask_inbox_files_once_and_reads_answers_from_any_channel()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let mut inputs = provenant_core::RootInputs::new(base.join("home"), base.join("assets"));
        inputs.state_dir = Some(base.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let host = provenant_core::HostId::from_bytes([1; 16]);
        let identity = Identity {
            project: provenant_core::ProjectId::from_bytes([2; 16]),
            host,
            inbox: provenant_fabric_runtime::identity::Address::new(host, "chair")?,
            client: "test".into(),
            cwd: provenant_records::AbsolutePath::new(&base)?,
            common_dir: provenant_records::AbsolutePath::new(&base)?,
            federation: None,
        };
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let service = InboxService::open(&roots.state, &identity, &clock, &cancel)?;
        let actor = identity.inbox.actor.to_string();
        let link = |ask: &provenant_fabric_runtime::graph::AskRequest, request: String| AskLink {
            extra: Default::default(),
            ask_id: ask.ask_id.clone(),
            kind: ask.kind,
            node: ask.node.clone(),
            rounds: ask.rounds,
            session: ask.session.clone(),
            wake_at: ask.wake_at,
            timeout: ask.timeout,
            request,
        };
        for (index, (option, text, expected)) in [
            (Some("stop"), None, Some(LoopDecision::Stop)),
            (Some("accept"), None, Some(LoopDecision::Accept)),
            (
                Some("extend"),
                None,
                Some(LoopDecision::Extend { rounds: 1 }),
            ),
            (
                None,
                Some("{\"decision\":\"extend\",\"rounds\":3}"),
                Some(LoopDecision::Extend { rounds: 3 }),
            ),
            (None, Some("extend by two"), None),
        ]
        .into_iter()
        .enumerate()
        {
            let mut ask = loop_ask("fixture", "review", index + 1, "chair-session");
            if index == 2 {
                // A deadline and default reach the inbox as its deadline and recommendation.
                ask.default = Some("stop".into());
                ask.wake_at = Some(
                    clock
                        .wall_now()?
                        .checked_add(provenant_core::DurationMicros::from_seconds(3600)?)?,
                );
            }
            let filing = AskFiling {
                graph_id: "fixture",
                instance_id: "instance-one",
                actor: &actor,
                ask: &ask,
            };
            let filed = graph_ask_file(&service, &filing, &cancel)?;
            assert!(!filed.closed);
            // Filing again, even with a deadline recomputed from the clock,
            // finds the request filed first.
            let mut later = ask.clone();
            later.wake_at = later.wake_at.map(|time| {
                time.checked_add(provenant_core::DurationMicros::from_seconds(5).unwrap())
                    .unwrap()
            });
            let again = graph_ask_file(
                &service,
                &AskFiling {
                    ask: &later,
                    ..filing
                },
                &cancel,
            )?;
            assert_eq!(again, filed);
            assert_eq!(filed.deadline, ask.wake_at);
            let request: provenant_core::HumanRequestId = filed.request.parse()?;
            let stored = link(&ask, filed.request.clone());
            let scope = AskScope {
                actor: &actor,
                ask: &stored,
            };
            assert_eq!(graph_ask_poll(&service, &scope, &cancel)?, None);
            let InboxResult::Item { item, .. } = service.execute(
                InboxInput::List {
                    extra: Default::default(),
                    id: Some(request),
                    session: None,
                    state: InboxFilter::All,
                    limit: 1,
                    cursor: None,
                },
                &cancel,
            )?
            else {
                return Err("missing request".into());
            };
            service.execute(
                InboxInput::Answer {
                    extra: Default::default(),
                    queue_control: None,
                    id: request,
                    action: if option.is_some() {
                        AnswerAction::Choose
                    } else {
                        AnswerAction::Reply
                    },
                    option_id: option.map(String::from),
                    text: text.map(String::from),
                    expect_revision: item.request.revision,
                    // Chat and the command line are the same answer to the graph.
                    channel: if index % 2 == 0 {
                        InteractionChannel::Chat
                    } else {
                        InteractionChannel::Cli
                    },
                    operation_id: None,
                },
                &cancel,
            )?;
            for _ in 0..2 {
                let reply = graph_ask_poll(&service, &scope, &cancel)?.ok_or("missing answer")?;
                assert_eq!(
                    (reply.option.as_deref(), reply.text.as_deref()),
                    (option, text)
                );
                assert_eq!(reply.actor, actor);
                assert!(reply.at.is_some());
                assert_eq!(
                    LoopDecision::parse(reply.option.as_deref(), reply.text.as_deref()).ok(),
                    expected
                );
            }
            let InboxResult::Item { item, .. } = service.execute(
                InboxInput::List {
                    extra: Default::default(),
                    id: Some(request),
                    session: None,
                    state: InboxFilter::All,
                    limit: 1,
                    cursor: None,
                },
                &cancel,
            )?
            else {
                return Err("missing answered request".into());
            };
            assert_eq!(
                item.delivery.ok_or("missing delivery")?.state,
                AnswerDeliveryState::Acknowledged
            );
            assert_eq!(item.request.chair_actor, identity.inbox.actor);
            assert_eq!(item.request.chair_session_id, ask.session);
            assert_eq!(item.request.request.title, ask.title);
            assert_eq!(item.request.request.recommended_option_id, ask.default);
            assert_eq!(item.request.request.deadline, ask.wake_at);
            if index == 1 {
                // The same ask under another graph instance is a new question.
                let fresh = AskFiling {
                    instance_id: "instance-two",
                    ..filing
                };
                let other = graph_ask_file(&service, &fresh, &cancel)?;
                assert_ne!(other.request, filed.request);
                let other_link = link(&ask, other.request);
                let other_scope = AskScope {
                    actor: &actor,
                    ask: &other_link,
                };
                assert_eq!(graph_ask_poll(&service, &other_scope, &cancel)?, None);
                graph_ask_close(&service, &other_scope, &cancel)?;
                assert_eq!(graph_ask_poll(&service, &other_scope, &cancel)?, None);
            }
            if index == 0 {
                service.execute(
                    InboxInput::Close {
                        extra: Default::default(),
                        id: request,
                        state: RequestState::Superseded,
                        reason: "Replace the decision".into(),
                        expect_revision: item.request.revision,
                        operation_id: None,
                    },
                    &cancel,
                )?;
                assert_eq!(
                    graph_ask_poll(&service, &scope, &cancel)?,
                    None,
                    "a superseded request reused its historical answer"
                );
                assert!(graph_ask_file(&service, &filing, &cancel)?.closed);
            }
            // Closing never reopens or withdraws an answered request.
            graph_ask_close(&service, &scope, &cancel)?;
            graph_ask_close(&service, &scope, &cancel)?;
        }
        let InboxResult::Listed { items, .. } = service.execute(
            InboxInput::List {
                extra: Default::default(),
                id: None,
                session: Some("chair-session".into()),
                state: InboxFilter::All,
                limit: 50,
                cursor: None,
            },
            &cancel,
        )?
        else {
            return Err("missing inbox listing".into());
        };
        assert_eq!(
            items.len(),
            6,
            "replay or cleanup created duplicate decisions"
        );
        let answered = items
            .iter()
            .filter(|item| item.state == RequestState::Answered)
            .count();
        assert_eq!(answered, 4);
        assert_eq!(
            items
                .iter()
                .filter(|item| item.state == RequestState::Superseded)
                .count(),
            2
        );
        // Missing inbox request returns Ok(None).
        let missing_ask = loop_ask("fixture", "review", 99, "chair-session");
        let missing_link = link(&missing_ask, "018f0000000070008000000000000099".into());
        let missing_scope = AskScope {
            actor: &actor,
            ask: &missing_link,
        };
        assert_eq!(graph_ask_poll(&service, &missing_scope, &cancel)?, None);
        graph_ask_close(&service, &missing_scope, &cancel)?;

        let empty_link = link(&missing_ask, "".into());
        let empty_scope = AskScope {
            actor: &actor,
            ask: &empty_link,
        };
        assert_eq!(graph_ask_poll(&service, &empty_scope, &cancel)?, None);
        graph_ask_close(&service, &empty_scope, &cancel)?;

        // Stored request failing to decode returns FacadeError::StateCorruptDetail.
        let corrupt_ask = loop_ask("fixture", "review", 100, "chair-session");
        let corrupt_filing = AskFiling {
            graph_id: "fixture",
            instance_id: "instance-corrupt",
            actor: &actor,
            ask: &corrupt_ask,
        };
        let corrupt_filed = graph_ask_file(&service, &corrupt_filing, &cancel)?;
        let corrupt_link = link(&corrupt_ask, corrupt_filed.request.clone());
        let corrupt_scope = AskScope {
            actor: &actor,
            ask: &corrupt_link,
        };
        {
            let conn = rusqlite::Connection::open(
                roots.state.as_path().join("fabric").join("fabric.sqlite3"),
            )?;
            conn.execute(
                "UPDATE human_requests SET record = X'deadbeef' WHERE id = ?1",
                rusqlite::params![corrupt_filed.request],
            )?;
        }
        match graph_ask_poll(&service, &corrupt_scope, &cancel) {
            Err(FacadeError::StateCorruptDetail { detail }) => {
                assert!(detail.contains("decode error"), "{detail}");
            }
            other => panic!("expected StateCorruptDetail, got {other:?}"),
        }

        Ok(())
    }

    /// A graph owner whose asks go through a real inbox and which runs no agents.
    struct InboxOwner<'a> {
        service: &'a InboxService<'a>,
        clock: &'a SystemClock,
        cancel: &'a CancelToken,
        actor: String,
    }

    impl InboxOwner<'_> {
        fn budget(&self) -> Result<WaitBudget, FacadeError> {
            WaitBudget::cli(self.clock.mono_now(), 5).map_err(|_| FacadeError::Busy)
        }
    }

    impl provenant_fabric_runtime::graph::AttemptOwner for InboxOwner<'_> {
        type Error = FacadeError;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }

        fn wall_now(&self) -> Option<provenant_core::WallTime> {
            self.clock.wall_now().ok()
        }

        fn actor(&self) -> String {
            self.actor.clone()
        }
        fn file_ask(
            &mut self,
            filing: AskFiling<'_>,
        ) -> Result<provenant_fabric_runtime::graph::AskFiled, FacadeError> {
            graph_ask_file(self.service, &filing, self.cancel)
        }
        fn node_ask(
            &mut self,
            scope: AskScope<'_>,
        ) -> Result<Option<provenant_fabric_runtime::graph::AskReply>, FacadeError> {
            graph_ask_poll(self.service, &scope, self.cancel)
        }
        fn close_node_ask(&mut self, scope: AskScope<'_>) -> Result<(), FacadeError> {
            graph_ask_close(self.service, &scope, self.cancel)
        }
        fn observe_or_start(
            &mut self,
            _key: &provenant_fabric_runtime::graph::AttemptKey,
            _node: provenant_fabric_runtime::graph::NodeInput<'_>,
            _route: &provenant_fabric_runtime::graph::GraphRoute,
            _access: provenant_fabric_runtime::graph::AccessMode,
            _worktree: Option<&str>,
            _replay: provenant_fabric_runtime::graph::Replay<'_>,
        ) -> Result<provenant_fabric_runtime::graph::AttemptObservation, FacadeError> {
            Err(FacadeError::OwnerUnavailable)
        }
    }

    #[derive(Default)]
    struct MemoryJournal(Option<provenant_fabric_runtime::graph::GraphCheckpoint>);

    impl provenant_fabric_runtime::graph::GraphJournal for MemoryJournal {
        type Error = std::convert::Infallible;

        fn load(
            &mut self,
            _graph_id: &str,
        ) -> Result<Option<provenant_fabric_runtime::graph::GraphCheckpoint>, Self::Error> {
            Ok(self.0.clone())
        }
        fn save(
            &mut self,
            checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
        ) -> Result<(), Self::Error> {
            self.0 = Some(checkpoint.clone());
            Ok(())
        }
    }

    #[test]
    fn graph_ask_is_one_open_request_and_a_chat_answer_resumes_the_node()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{
            GraphDocument, GraphStatus, NodeState, advance_with_budget,
        };
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let mut inputs = provenant_core::RootInputs::new(base.join("home"), base.join("assets"));
        inputs.state_dir = Some(base.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let host = provenant_core::HostId::from_bytes([1; 16]);
        let identity = Identity {
            project: provenant_core::ProjectId::from_bytes([2; 16]),
            host,
            inbox: provenant_fabric_runtime::identity::Address::new(host, "chair")?,
            client: "test".into(),
            cwd: provenant_records::AbsolutePath::new(&base)?,
            common_dir: provenant_records::AbsolutePath::new(&base)?,
            federation: None,
        };
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let service = InboxService::open(&roots.state, &identity, &clock, &cancel)?;
        let mut owner = InboxOwner {
            service: &service,
            clock: &clock,
            cancel: &cancel,
            actor: identity.inbox.actor.to_string(),
        };
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "graph_id": "chat-answer", "decision_session": "chair-session",
            "nodes": [{"id": "choose", "kind": "decide", "access": "read_only", "decide": {"on_unanswered":"block_dependants",
                "question": "Ship the change?",
                "options": [{"id": "ship", "label": "Ship"}, {"id": "hold", "label": "Hold"}]}}]
        }))?;
        let mut journal = MemoryJournal::default();
        let limits = Default::default();
        let graph_budget = Default::default();
        let list = |state| {
            service.execute(
                InboxInput::List {
                    extra: Default::default(),
                    id: None,
                    session: Some("chair-session".into()),
                    state,
                    limit: 50,
                    cursor: None,
                },
                &cancel,
            )
        };
        // Saving the checkpoint twice leaves one open request.
        for _ in 0..2 {
            let run =
                advance_with_budget(&document, &mut owner, &mut journal, &limits, &graph_budget)?;
            assert_eq!(run.status, GraphStatus::Pending);
        }
        let InboxResult::Listed { items, .. } = list(InboxFilter::Open)? else {
            return Err("missing inbox listing".into());
        };
        let [open] = &items[..] else {
            return Err("expected exactly one open request".into());
        };
        service.execute(
            InboxInput::Answer {
                extra: Default::default(),
                queue_control: None,
                id: open.id,
                action: AnswerAction::Choose,
                option_id: Some("hold".into()),
                text: None,
                expect_revision: open.revision,
                channel: InteractionChannel::Chat,
                operation_id: None,
            },
            &cancel,
        )?;
        let run = advance_with_budget(&document, &mut owner, &mut journal, &limits, &graph_budget)?;
        assert_eq!(run.status, GraphStatus::Complete);
        assert_eq!(run.checkpoint.nodes[0].state, NodeState::Succeeded);
        assert!(run.checkpoint.asks.is_empty());
        let InboxResult::Listed { items, .. } = list(InboxFilter::Open)? else {
            return Err("missing inbox listing".into());
        };
        assert!(items.is_empty(), "the answered request is still open");
        let InboxResult::Listed { items, .. } = list(InboxFilter::All)? else {
            return Err("missing inbox listing".into());
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, RequestState::Answered);
        Ok(())
    }

    #[test]
    fn graph_decide_asks_stay_fresh_across_repeated_cancel_and_resume()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_fabric_runtime::graph::{
            GraphDocument, GraphStatus, NodeState, advance_with_budget, resume_with_budget,
        };
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let mut inputs = provenant_core::RootInputs::new(base.join("home"), base.join("assets"));
        inputs.state_dir = Some(base.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let host = provenant_core::HostId::from_bytes([1; 16]);
        let identity = Identity {
            project: provenant_core::ProjectId::from_bytes([2; 16]),
            host,
            inbox: provenant_fabric_runtime::identity::Address::new(host, "chair")?,
            client: "test".into(),
            cwd: provenant_records::AbsolutePath::new(&base)?,
            common_dir: provenant_records::AbsolutePath::new(&base)?,
            federation: None,
        };
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let service = InboxService::open(&roots.state, &identity, &clock, &cancel)?;
        let mut owner = InboxOwner {
            service: &service,
            clock: &clock,
            cancel: &cancel,
            actor: identity.inbox.actor.to_string(),
        };
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "graph_id": "decide-cancel", "decision_session": "chair-session",
            "nodes": [{"id": "choose", "kind": "decide", "access": "read_only", "decide": {"on_unanswered":"block_dependants",
                "question": "Ship the change?",
                "options": [{"id": "ship", "label": "Ship"}, {"id": "hold", "label": "Hold"}]}}]
        }))?;
        let mut journal = MemoryJournal::default();
        let limits = Default::default();
        let graph_budget = Default::default();
        advance_with_budget(&document, &mut owner, &mut journal, &limits, &graph_budget)?;
        for _ in 0..2 {
            journal.0.as_mut().ok_or("missing checkpoint")?.cancelled = true;
            let cancelled =
                advance_with_budget(&document, &mut owner, &mut journal, &limits, &graph_budget)?;
            assert_eq!(cancelled.status, GraphStatus::Cancelled);
            resume_with_budget(
                &document,
                &mut owner,
                &mut journal,
                &limits,
                &graph_budget,
                &[],
            )?;
        }
        let checkpoint = journal.0.as_ref().ok_or("missing checkpoint")?;
        assert_eq!(checkpoint.asks[0].ask_id, "choose.ask-3");
        let InboxResult::Listed { items, .. } = service.execute(
            InboxInput::List {
                extra: Default::default(),
                id: None,
                session: Some("chair-session".into()),
                state: InboxFilter::All,
                limit: 50,
                cursor: None,
            },
            &cancel,
        )?
        else {
            return Err("missing inbox listing".into());
        };
        // Each resume raised a new request; the third is not a replay of the second.
        assert_eq!(items.len(), 3);
        let open: Vec<_> = items
            .iter()
            .filter(|item| item.state == RequestState::Open)
            .collect();
        assert_eq!(open.len(), 1);
        service.execute(
            InboxInput::Answer {
                extra: Default::default(),
                queue_control: None,
                id: open[0].id,
                action: AnswerAction::Choose,
                option_id: Some("ship".into()),
                text: None,
                expect_revision: open[0].revision,
                channel: InteractionChannel::Cli,
                operation_id: None,
            },
            &cancel,
        )?;
        let run = advance_with_budget(&document, &mut owner, &mut journal, &limits, &graph_budget)?;
        assert_eq!(run.status, GraphStatus::Complete);
        assert_eq!(run.checkpoint.nodes[0].state, NodeState::Succeeded);
        let verdict = run.checkpoint.nodes[0]
            .outputs
            .as_ref()
            .and_then(|o| o.verdict.as_deref());
        assert_eq!(verdict, Some("ship"));
        Ok(())
    }
}

#[cfg(test)]
mod result_tests {
    #[allow(dead_code)] // The custom worktree driver includes this module without libtest.
    fn graph_status_fixture() -> provenant_fabric_runtime::graph::GraphRun {
        let checkpoint = serde_json::from_value(serde_json::json!({
            "schema_version": 2, "graph_id": "fixture", "plan_digest": "digest",
            "nodes": [
                {"id":"ordinary", "state":"failed", "worktree":null,
                 "advance_note":"repair this", "attempts":[
                    {"launched":true,"key":{"graph_id":"fixture","node_id":"ordinary","route_index":0, "attempt": 1},
                     "route":{"alias":"first"},"state":"terminal","attempt_ref":"old","outcome":"task_failed","launch_actor":"actor"},
                    {"launched":true,"key":{"graph_id":"fixture","node_id":"ordinary","route_index":1, "attempt": 2},
                     "route":{"adapter":"codex","model":"latest","effort":"high"},"state":"terminal","attempt_ref":"new","outcome":"task_failed","launch_actor":"actor"}]},
                {"id":"composite", "state":"running", "worktree":null, "children":["member"], "attempts":[]},
                {"id":"member", "state":"running", "worktree":null, "attempts":[],
                 "ci":{"state":"pending","summary":"waiting","head_sha":"abc","check_names":["build"],"elapsed_seconds":12}},
                {"id":"loop-member", "state":"pending", "worktree":null, "attempts":[],
                 "round":{"loop_id":"loop","round":1,"node_id":"member","until":false,"previous_gate":null}}
            ]
        })).unwrap();
        super::graph_snapshot(checkpoint)
    }

    #[test]
    fn graph_status_waits_match_json_and_human() {
        let run = graph_status_fixture();
        let wire = serde_json::to_value(&run).unwrap();
        let waits = wire["waits"].as_array().unwrap();
        let ci = waits.iter().find(|wait| wait["node"] == "member").unwrap();
        assert_eq!(ci["wait"], "ci");
        assert_eq!(ci["disposition"], "running");
        let human = super::graph_human(&run);
        let row = human
            .lines()
            .find(|line| line.starts_with("  member:"))
            .unwrap();
        for part in [
            "wait=ci",
            "disposition=running",
            "code=unavailable",
            "current_attempt=unavailable",
            "failures=\"unavailable\"",
            "wake_at=unavailable",
            "next=unavailable",
        ] {
            assert!(row.contains(part), "{row}: missing {part}");
        }
    }

    #[test]
    fn node_review_base_uses_its_worktree_not_the_invoking_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::result_tests::node_review_base_uses_its_worktree_not_the_invoking_checkout",
        )? {
            return Ok(());
        }
        use super::*;
        use provenant_fabric_runtime::graph::AttemptOwner;
        struct FreeWorkers;
        impl WorkerObserver for FreeWorkers {
            fn observe_roots(
                &self,
                _: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy>
            {
                Default::default()
            }
        }
        for layout in [
            "ordinary",
            "separate-git-dir",
            "bare-linked",
            "native-alternates",
        ] {
            let mut rig = crate::worktree_tests::repository()?;
            let mut alternate_source = None;
            let git = |rig: &crate::worktree_tests::support::TestRig, args: &[&str]| {
                crate::worktree_tests::git(rig, args)
            };
            match layout {
                "separate-git-dir" => {
                    let metadata = rig.root.join("metadata");
                    git(
                        &rig,
                        &[
                            "init",
                            "--separate-git-dir",
                            metadata.to_str().ok_or("metadata path")?,
                        ],
                    )?;
                }
                "bare-linked" => {
                    let bare = rig.root.join("bare.git");
                    let selected = rig.root.join("selected");
                    git(
                        &rig,
                        &[
                            "clone",
                            "--bare",
                            "-q",
                            rig.project.to_str().ok_or("source path")?,
                            bare.to_str().ok_or("bare path")?,
                        ],
                    )?;
                    git(
                        &rig,
                        &[
                            "--git-dir",
                            bare.to_str().ok_or("bare path")?,
                            "worktree",
                            "add",
                            "-b",
                            "selected",
                            selected.to_str().ok_or("selected path")?,
                            "HEAD",
                        ],
                    )?;
                    rig.project = selected;
                }
                "native-alternates" => {
                    let selected = rig.root.join("selected");
                    git(
                        &rig,
                        &[
                            "clone",
                            "--shared",
                            "-q",
                            rig.project.to_str().ok_or("source path")?,
                            selected.to_str().ok_or("selected path")?,
                        ],
                    )?;
                    // Alternates are accepted as a read-only source; project
                    // identity discovery still uses the ordinary host checkout.
                    alternate_source = Some(selected);
                }
                _ => {}
            }
            let original = crate::worktree_tests::git(&rig, &["rev-parse", "HEAD"])?;
            let lane = rig.root.join("lane");
            crate::worktree_tests::git(
                &rig,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    lane.to_str().ok_or("lane path")?,
                    "HEAD",
                ],
            )?;
            std::fs::write(rig.project.join("changed"), "new")?;
            crate::worktree_tests::git(&rig, &["add", "changed"])?;
            crate::worktree_tests::git(&rig, &["commit", "-qm", "advance invoking checkout"])?;
            let moved = crate::worktree_tests::git(&rig, &["rev-parse", "HEAD"])?;
            assert_ne!(original, moved);
            let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
            let factory = Factory {
                context: Context::open(roots, &rig.home, &rig.project)?,
                project_attribution: false,
                clock: SystemClock,
                backoff: ThreadPause,
                executor: SystemExecutor::new(1)?,
                home: rig.home.clone(),
                cwd: rig.project.clone(),
                assets: rig.project.clone(),
                host_launch: None,
                workers: &FreeWorkers,
            };
            let cancel = CancelToken::new();
            let mut owner = BoundGraphOwner {
                writer_launch_budget: None,
                admission_timeout: None,
                launch_warnings: Vec::new(),
                repo_facts: Default::default(),
                capability_overrides: (Vec::new(), Vec::new()),
                factory: &factory,
                integration_base: None,
                integration_branch: None,
                network: None,
                exclude: Vec::new(),
                budget: WaitBudget::cli(factory.clock.mono_now(), 30)?,
                cancel: &cancel,
                prices: None,
                tick: false,
            };
            assert_eq!(
                owner.resolve_review_base("HEAD", Some(lane.to_str().ok_or("lane path")?))?,
                Some(original.clone())
            );
            if let Some(source) = alternate_source {
                assert_eq!(
                    owner.resolve_review_base(
                        "HEAD",
                        Some(source.to_str().ok_or("alternate source")?)
                    )?,
                    Some(original)
                );
            }
            assert_eq!(owner.resolve_review_base("HEAD", None)?, Some(moved));
            // The graph's selected checkout uses the same command scalar cap.
            owner.repo_facts = provenant_confinement::worktrees::RepoFacts::with_limits(
                provenant_os::exec::DEFAULT_CAPTURE_LIMIT,
                1,
            )?;
            assert!(matches!(
                owner.resolve_review_base("HEAD", Some(lane.to_str().ok_or("lane path")?)),
                Err(FacadeError::Io { operation, .. })
                    if operation == provenant_fabric_runtime::coordination::facade::REPOSITORY_FACT_LIMIT_OPERATION
            ));
            owner.integration_branch = Some(crate::worktree_tests::git(
                &rig,
                &["symbolic-ref", "--short", "HEAD"],
            )?);
            assert!(matches!(
                owner.integration_head(),
                Err(FacadeError::Io { operation, .. })
                    if operation == provenant_fabric_runtime::coordination::facade::REPOSITORY_FACT_LIMIT_OPERATION
            ));
        }
        Ok(())
    }

    #[test]
    fn graph_status_names_blocking_upstream() {
        let mut run = graph_status_fixture();
        let node = &mut run.checkpoint.nodes[1];
        node.state = provenant_fabric_runtime::graph::NodeState::Blocked;
        node.advance_note = Some("blocked by ordinary (Failed)".into());
        assert!(
            super::graph_human(&run).contains("composite: Blocked (blocked by ordinary (Failed))")
        );
        assert!(
            super::graph_human::graph_human_full(&run)
                .contains("error=blocked by ordinary (Failed)")
        );
        let (summary, _) = super::graph_human::graph_summary(&serde_json::to_value(&run).unwrap());
        assert!(format!("{summary:?}").contains("blocked by ordinary (Failed)"));
    }

    #[test]
    fn graph_status_renders_invalid_input_field_and_reason() {
        let mut run = graph_status_fixture();
        let node = &mut run.checkpoint.nodes[0];
        node.state = provenant_fabric_runtime::graph::NodeState::Blocked;
        node.advance_note = Some("node ordinary: the launch failed [invalid_input]: input exceeds the 1 MiB limit; check the named input field and retry".into());
        let human = super::graph_human(&run);
        let machine = serde_json::to_value(&run).unwrap();
        for text in [human, machine.to_string()] {
            assert!(text.contains("input"));
            assert!(text.contains("1 MiB"));
            assert!(text.contains("retry"));
        }
    }

    #[test]
    fn graph_status_renders_unreadable_input_without_source_text() {
        use provenant_fabric_runtime::coordination::facade::FacadeError;
        use provenant_records::diagnostic::IoFact;
        let diagnostic = FacadeError::Io {
            operation: "TOKEN_SENTINEL".into(),
            path: Some("/private/host".into()),
            delivery_limit: None,
            delivery_stage: None,
            resource: None,
            input_failure: Some(IoFact::InputUnreadable),
            cause: None,
        }
        .diagnostic();
        let mut run = graph_status_fixture();
        let node = &mut run.checkpoint.nodes[0];
        node.state = provenant_fabric_runtime::graph::NodeState::Blocked;
        node.advance_note = Some(format!(
            "node ordinary: the launch failed: [{}] {}; {}",
            diagnostic.code,
            diagnostic.next.unwrap(),
            diagnostic.detail.unwrap()
        ));
        let human = super::graph_human(&run);
        let machine = serde_json::to_value(&run).unwrap().to_string();
        for text in [human, machine] {
            assert!(text.contains("input could not be read"));
            assert!(text.contains("retry"));
            assert!(!text.contains("TOKEN_SENTINEL"));
            assert!(!text.contains("/private/host"));
        }
    }

    #[test]
    fn graph_status_shows_review_substitution_for_a_completed_member() {
        let mut run = graph_status_fixture();
        let member = &mut run.checkpoint.nodes[2];
        member.state = provenant_fabric_runtime::graph::NodeState::Succeeded;
        member.ci = None;
        let mut attempt = run.checkpoint.nodes[0].attempts[1].clone();
        attempt.review_substitution = true;
        run.checkpoint.nodes[2].attempts.push(attempt);
        assert!(super::graph_human(&run).contains("member: Succeeded (review substitute)"));
        assert!(
            serde_json::to_value(&run).unwrap()["checkpoint"]["nodes"][2]["attempts"][0]["review_substitution"]
                == true
        );
    }

    #[test]
    fn graph_status_full_shows_node_warnings() {
        let mut run = graph_status_fixture();
        run.checkpoint.nodes[0].outputs = Some(serde_json::from_value(serde_json::json!({
            "schema_version": 1, "result": null, "verdict": null, "findings": [],
            "branch": null, "commit": null, "warnings": ["equal_base_and_head: review range is empty"]
        })).unwrap());
        assert!(
            super::graph_human::graph_human_full(&run)
                .contains("warning: equal_base_and_head: review range is empty")
        );
    }

    #[test]
    fn graph_status_full_lists_checkpoint_nodes_attempts_and_errors() {
        let run = graph_status_fixture();
        let full = super::graph_human::graph_human_full(&run);
        let rows: Vec<_> = full.lines().filter(|line| line.starts_with("  ")).collect();
        assert_eq!(rows.len(), 4);
        for (row, id) in rows
            .iter()
            .zip(["ordinary", "composite", "member", "loop-member"])
        {
            assert!(row.starts_with(&format!("  {id}: ")), "{row}");
        }
        assert!(
            rows[0]
                .contains("adapter=codex model=latest effort=high attempt=new outcome=TaskFailed error=repair this")
        );
        assert!(!rows[0].contains("first"));
        let mut review = run.clone();
        review.checkpoint.nodes[0]
            .attempts
            .last_mut()
            .unwrap()
            .outcome = Some(provenant_fabric_runtime::graph::GraphAttemptOutcome::ReviewRequired);
        assert!(super::graph_human::graph_human_full(&review).contains("outcome=ReviewRequired"));
        assert!(rows[1].contains("route=none attempt=none"));
        assert!(rows[2].contains("CI waiting elapsed=12s checks=build head=abc"));
        assert!(full.contains("Advance error: repair this"));
        let mut without_ref = run.clone();
        without_ref.checkpoint.nodes[0]
            .attempts
            .last_mut()
            .unwrap()
            .attempt_ref = None;
        assert!(
            super::graph_human::graph_human_full(&without_ref)
                .contains("model=latest effort=high attempt=none")
        );
    }

    #[test]
    fn graph_status_full_shows_each_member_source_commit() {
        let mut run = graph_status_fixture();
        let first = "1".repeat(40);
        let second = "2".repeat(40);
        run.checkpoint.bases = provenant_fabric_runtime::graph::GraphBaseBinding::new(
            Some(provenant_core::GitOid::parse(&first).unwrap()),
            Some(provenant_core::GitOid::parse(&second).unwrap()),
        );
        run.checkpoint.nodes[1].source_commit = Some(first.clone());
        run.checkpoint.nodes[1].review_base = Some(second.clone());
        run.checkpoint.nodes[2].source_commit = Some(second.clone());
        run.checkpoint.nodes[3].source_binding = Some(
            serde_json::from_value(serde_json::json!({"type":"node", "node":"member"})).unwrap(),
        );
        let full = super::graph_human::graph_human_full(&run);
        assert!(full.contains(&format!("Graph bases: review={first} integration={second}")));
        assert!(
            full.lines()
                .any(|row| row.starts_with("  composite:")
                    && row.contains(&format!("source={first}")))
        );
        assert!(
            full.lines().any(
                |row| row.starts_with("  member:") && row.contains(&format!("source={second}"))
            )
        );
        assert!(
            full.lines().any(|row| row.starts_with("  composite:")
                && row.contains(&format!("review_base={second}")))
        );
        assert!(
            full.lines()
                .any(|row| row.starts_with("  loop-member:") && row.contains("source=pending"))
        );
        let json = serde_json::to_value(&run).unwrap();
        assert!(json["checkpoint"].get("bases").is_none());
        assert_eq!(
            json["checkpoint"]["nodes"][3]["source_binding"]["node"],
            "member"
        );
        assert_eq!(json["checkpoint"]["nodes"][1]["review_base"], second);
    }

    #[test]
    fn source_identity_must_match_the_bound_writer() {
        let mut run = graph_status_fixture();
        let identity = provenant_records::run::SourceIdentity {
            device: 7,
            inode: 9,
        };
        let path = std::path::Path::new("/fixture/writer");
        run.checkpoint.nodes[0].writer_binding =
            Some(provenant_fabric_runtime::graph::WriterWorktreeBinding {
                extra: Default::default(),
                carry_examined: false,
                carried_paths: Vec::new(),
                shared_worktree: None,
                source_directory_identity: Some(identity.clone()),
                worktree: path.display().to_string(),
                head: "1".repeat(40),
            });
        assert!(super::writer_source_identity_matches(
            &run.checkpoint,
            path,
            &identity
        ));
        let other = provenant_records::run::SourceIdentity {
            device: 7,
            inode: 10,
        };
        assert!(!super::writer_source_identity_matches(
            &run.checkpoint,
            path,
            &other
        ));
        run.checkpoint.nodes[0]
            .writer_binding
            .as_mut()
            .unwrap()
            .source_directory_identity = None;
        assert!(!super::writer_source_identity_matches(
            &run.checkpoint,
            path,
            &identity
        ));
    }

    #[test]
    fn graph_status_shows_bound_host_checkout_paths() {
        let mut run = graph_status_fixture();
        run.checkpoint.nodes[0].writer_binding =
            Some(provenant_fabric_runtime::graph::WriterWorktreeBinding {
                extra: Default::default(),
                carry_examined: false,
                carried_paths: Vec::new(),
                shared_worktree: None,
                source_directory_identity: None,
                worktree: "/private/host/writer".into(),
                head: "1".repeat(40),
            });
        let dependency = run.checkpoint.nodes[0].clone();
        run.checkpoint.nodes[0]
            .settled_dependency_snapshots
            .insert("upstream".into(), dependency);
        let snapshot = super::graph_snapshot(run.checkpoint);
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(json.contains("/private/host/writer"));
        assert!(json.contains(&"1".repeat(40)));
        assert!(
            snapshot.checkpoint.nodes[0]
                .settled_dependency_snapshots
                .contains_key("upstream")
        );
    }

    #[test]
    fn graph_full_status_connects_attempts_inputs_and_settlement() {
        let mut run = graph_status_fixture();
        let node = &mut run.checkpoint.nodes[0];
        node.attempts[1].input_cap = Some(262144);
        node.attempts[1].input_cap_source = Some(provenant_records::Layer::Host);
        node.attempts[1].input_manifest = Some(serde_json::from_value(serde_json::json!({
            "schema_version":1, "source_commit":"1111111111111111111111111111111111111111",
            "review_base":"2222222222222222222222222222222222222222", "graph_review_base":"3333333333333333333333333333333333333333", "integration_base":"4444444444444444444444444444444444444444",
            "applied_route":{"adapter":"fixture", "model":"fixture/model"}, "omitted":0,
            "inputs":[{"producer_node":"producer", "producer_attempt":{"graph_id":"fixture", "node_id":"producer", "route_index":0, "attempt": 1},
                "kind":"commit", "required":true, "producer_result_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "commit":"1111111111111111111111111111111111111111", "delivery":"delivered", "file_delivery":"omitted"}]
        })).unwrap());
        node.outputs = Some(
            serde_json::from_value(serde_json::json!({
                "schema_version":2, "result":null, "verdict":"VERDICT: PASS", "findings":[],
                "branch":null, "commit":"1111111111111111111111111111111111111111", "warnings":[]
            }))
            .unwrap(),
        );
        let json = serde_json::to_value(&run).unwrap();
        let attempt = &json["checkpoint"]["nodes"][0]["attempts"][1];
        assert_eq!(
            attempt["input_manifest"]["applied_route"]["model"],
            "fixture/model"
        );
        assert_eq!(
            attempt["input_manifest"]["inputs"][0]["producer_attempt"]["node_id"],
            "producer"
        );
        assert_eq!(
            attempt["input_manifest"]["inputs"][0]["delivery"],
            "delivered"
        );
        assert_eq!(
            attempt["input_manifest"]["graph_review_base"],
            "3333333333333333333333333333333333333333"
        );
        assert_eq!(
            attempt["input_manifest"]["integration_base"],
            "4444444444444444444444444444444444444444"
        );
        assert_eq!(attempt["outcome"], "task_failed");
        assert_eq!(attempt["input_cap_source"], "host");
        let text = super::graph_human::graph_human_full(&run);
        for fact in [
            "fixture/model",
            "producer",
            "selected_input",
            "required=true",
            "delivery=Delivered",
            "file=Omitted",
            "source=111111",
            "review_base=222222",
            "input_limit=262144",
            "input_limit_source=configured",
            "TaskFailed",
            "outputs digest=",
        ] {
            assert!(text.contains(fact), "missing {fact}: {text}");
        }
    }

    #[test]
    fn cancelled_graph_status_shows_reason() {
        let mut run = graph_status_fixture();
        run.checkpoint.cancelled = true;
        run.checkpoint.cancel_reason = Some("requested by chair".into());
        let run = super::graph_snapshot(run.checkpoint);
        assert!(super::graph_human(&run).contains("Cancellation reason: requested by chair"));
        let json = serde_json::to_value(&run).unwrap();
        assert_eq!(json["checkpoint"]["cancel_reason"], "requested by chair");
    }

    #[test]
    fn graph_status_compact_and_json_remain_unchanged() {
        let run = graph_status_fixture();
        let ordinary = super::graph_human(&run);
        let globals = provenant_cli::Globals::default();
        assert_eq!(super::graph_display(&run, "status", &globals), ordinary);
        let globals = provenant_cli::Globals {
            full: true,
            ..Default::default()
        };
        assert_eq!(
            super::graph_display(&run, "status", &globals),
            super::graph_human::graph_human_full(&run)
        );
        assert_eq!(super::graph_display(&run, "run", &globals), ordinary);
        assert!(ordinary.lines().any(
            |row| row.starts_with("  ordinary: Failed outcome=TaskFailed ")
                && row.contains("wait=none disposition=terminal")
        ));
        assert!(
            ordinary.contains("  composite: Running (1 members) wait=none disposition=running")
        );
        assert!(ordinary.contains("  member: Running CI waiting"));
        assert!(!ordinary.contains("loop-member"));
        assert!(!ordinary.contains(" attempt=new"));
        let result =
            provenant_records::CommandResult::new("status", provenant_records::Outcome::Ok, &run);
        let mut outputs = Vec::new();
        for full in [false, true] {
            let globals = provenant_cli::Globals {
                json: true,
                full,
                ..Default::default()
            };
            assert_eq!(super::graph_display(&run, "status", &globals), ordinary);
            let mut bytes = Vec::new();
            provenant_cli::render(
                &result,
                globals.render_mode(&ordinary, false, None),
                &mut bytes,
            )
            .unwrap();
            outputs.push(bytes);
        }
        assert_eq!(outputs[0], outputs[1]);
        let json: serde_json::Value = serde_json::from_slice(&outputs[0]).unwrap();
        assert_eq!(json["data"], serde_json::to_value(&run).unwrap());
    }

    #[test]
    fn paused_graph_status_and_resume_show_the_pause_reason() {
        let mut run = graph_status_fixture();
        run.checkpoint.set_pause(
            provenant_records::pause::PauseCause::InvalidPlanExpansion,
            "invalid planner fragment: missing nodes",
        );
        run.status = provenant_fabric_runtime::graph::GraphStatus::Paused;
        let globals = provenant_cli::Globals::default();
        for command in ["status", "retry"] {
            let human = super::graph_display(&run, command, &globals);
            assert!(
                human.contains("Pause reason: invalid planner fragment: missing nodes"),
                "{command}: {human}"
            );
        }
        let (summary, _) = super::graph_human::graph_summary(&serde_json::to_value(&run).unwrap());
        assert!(
            summary
                .lines
                .iter()
                .any(|row| { row == "paused: invalid planner fragment: missing nodes" })
        );

        run.checkpoint.set_pause(
            provenant_records::pause::PauseCause::InvalidPlanExpansion,
            &"x".repeat(2048),
        );
        let human = super::graph_display(&run, "status", &globals);
        let reason_line = human
            .lines()
            .find(|line| line.starts_with("Pause reason: "))
            .unwrap_or_default();
        assert!(reason_line.chars().count() <= 1024 + "Pause reason: ".chars().count() + 1);

        run.checkpoint.set_pause(
            provenant_records::pause::PauseCause::InvalidPlanExpansion,
            "before\u{1b}[31mafter",
        );
        let human = super::graph_display(&run, "status", &globals);
        assert!(human.contains("Pause reason: before[31mafter"));
        assert!(!human.contains('\u{1b}'));
        let (summary, _) = super::graph_human::graph_summary(&serde_json::to_value(&run).unwrap());
        assert!(
            summary
                .lines
                .iter()
                .any(|line| line == "paused: before[31mafter")
        );
    }

    #[test]
    fn graph_status_reads_without_advancing_checkpoint() -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::result_tests::graph_status_reads_without_advancing_checkpoint",
        )? {
            return Ok(());
        }
        use super::*;
        use provenant_fabric_runtime::graph::{
            FileJournal, GraphDocument, GraphExecution, GraphJournal,
        };
        struct FreeWorkers;
        impl WorkerObserver for FreeWorkers {
            fn observe_roots(
                &self,
                roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy>
            {
                roots
                    .iter()
                    .cloned()
                    .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
                    .collect()
            }
        }
        let rig = crate::worktree_tests::support::TestRig::new()?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots.clone(), &rig.home, &rig.project)
                .map_err(|error| format!("open fixture context: {error}"))?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &FreeWorkers,
        };
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        let project = factory.context.identity.project;
        let document: GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1, "graph_id":"fixture", "nodes":[
                {"id":"ordinary","role":"plan","access":"read_only","prompt":"test","route":{"alias":"senior"}}]
        }))?;
        let mut checkpoint = graph_status_fixture().checkpoint;
        // Status exercises retained diagnostics on this one planned node.
        checkpoint.nodes.truncate(1);
        checkpoint.nodes[0].attempts.remove(0);
        checkpoint.nodes[0].attempts[0].key.route_index = 0;
        let refusal = dispatch_refused(provenant_cli::run::Fail {
            status: provenant_records::Outcome::Refused,
            kind: provenant_run::ErrorKind::Refused,
            message: "setup script failed: missing pnpm ghp_abcdefghijklmnopqrstuvwxyz0123456789"
                .into(),
            detail: None,
            projection: None,
        });
        checkpoint.nodes[0].advance_note = refusal.diagnostic().detail;
        checkpoint.nodes[0].advance_code = Some("dispatch_refused".into());
        checkpoint.nodes[0].attempts.clear();
        let display = "node ordinary expansion paused: planner fragment invalid: invalid fragment: missing nodes; fallback expansion paused: source requires a full commit ID";
        checkpoint.set_pause(
            provenant_records::pause::PauseCause::InvalidPlanExpansion,
            display,
        );
        checkpoint.nodes[0].expansion_pause = Some(format!(
            "{display}\n[planner-fragment-retry-context:{}",
            provenant_core::hex(b"invalid fragment: missing nodes")
        ));
        let mut journal = FileJournal::open(
            &roots.state,
            project,
            "fixture",
            budget,
            &cancel,
            &factory.clock,
        )?;
        journal.bind(GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.clone(),
            document,
        })?;
        journal.prepare_fixture_checkpoint(&mut checkpoint)?;
        journal.save(&checkpoint)?;
        drop(journal);
        let before = FileJournal::read_checkpoint(&roots.state, project, "fixture")?.unwrap();
        let status = factory.graph(
            GraphInput::Status {
                extra: Default::default(),
                id: "fixture".into(),
            },
            budget,
            &cancel,
        )?;
        let reason = status.checkpoint.pause_reason().unwrap();
        assert!(
            reason.contains("invalid fragment: missing nodes"),
            "{reason}"
        );
        assert!(reason.find("invalid fragment") < reason.find("fallback expansion paused"));
        let human = super::graph_display(&status, "status", &provenant_cli::Globals::default());
        assert!(human.contains("invalid fragment: missing nodes"), "{human}");
        let json = serde_json::to_value(&status)?;
        assert!(
            json["checkpoint"]["pause"]["reason"]
                .as_str()
                .unwrap()
                .contains("invalid fragment: missing nodes")
        );
        let refusal_reason = status.checkpoint.nodes[0].advance_note.as_deref().unwrap();
        assert!(refusal_reason.contains("setup script failed: missing pnpm"));
        assert!(refusal_reason.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(!refusal_reason.contains("receipt"));
        assert!(status.checkpoint.nodes[0].attempts.is_empty());
        assert!(human.contains("setup script failed: missing pnpm"));
        assert!(
            json["checkpoint"]["nodes"][0]["advance_note"]
                .as_str()
                .unwrap()
                .contains("setup script failed: missing pnpm")
        );
        assert_eq!(
            FileJournal::read_checkpoint(&roots.state, project, "fixture")?.unwrap(),
            before
        );
        Ok(())
    }

    #[test]
    fn labels_differing_only_by_case_get_distinct_lowercase_files() {
        use super::graph_inputs::file_name;
        let (upper, lower) = (file_name("Review"), file_name("review"));
        assert_ne!(upper, lower);
        for name in [&upper, &lower] {
            let stem = name.strip_suffix(".md").expect("markdown file");
            assert!(
                stem.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
        }
        assert_eq!(file_name("review"), lower, "stable across calls");
    }

    #[test]
    fn remote_upstream_is_materialised_and_unreachable_peer_is_named()
    -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::result_tests::remote_upstream_is_materialised_and_unreachable_peer_is_named",
        )? {
            return Ok(());
        }
        use super::*;
        use provenant_fabric_runtime::graph::{AttemptKey, InputRequest, MaterialisedInput};
        use std::os::unix::fs::PermissionsExt;
        struct FreeWorkers;
        impl WorkerObserver for FreeWorkers {
            fn observe_roots(
                &self,
                _roots: &[PathBuf],
            ) -> std::collections::BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy>
            {
                Default::default()
            }
        }
        let mut rig = crate::worktree_tests::support::TestRig::new()?;
        let project = rig.home.join("project");
        std::fs::rename(&rig.project, &project)?;
        rig.project = project;
        let remote_host = provenant_core::HostId::from_bytes([9; 16]);
        let attempt = provenant_core::AttemptId::from_bytes([8; 16]);
        let ssh = rig.root.join("ssh");
        let response = rig.root.join("response");
        let health = rig.root.join("health");
        std::fs::write(
            &ssh,
            super::peer_tests::probing_ssh(&health, &format!("cat '{}'\n", response.display())),
        )?;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(
            rig.state.join("config.toml"),
            format!(
                "schema_version=1\n[gc]\nfree_floor='1B'\n[domains.fabric]\nssh_executable={:?}\n[domains.fabric.peers.studio]\nhost='{remote_host}'\ndestination='studio'\n",
                ssh.to_string_lossy()
            ),
        )?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots, &rig.home, &rig.project)
                .map_err(|error| format!("open fixture context: {error}"))?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &FreeWorkers,
        };
        let text = format!("full {} end-of-remote-result", "remote ".repeat(1400));
        let target = AttemptTarget {
            extra: Default::default(),
            host: Some(remote_host),
            attempt,
        };
        let digest = provenant_core::Digest::from_bytes(
            *provenant_records::CanonicalV1::file_digest(text.as_bytes()).bytes(),
        );
        let locator = ProjectLocator::new(&factory.context.identity, &rig.home)?;
        let origin =
            provenant_records::WorkKey::new(factory.context.identity.project, "g", "review", 1)?;
        super::peer_tests::write_health_reply(&health, remote_host, locator.key.clone())?;
        let mut reply = PeerResponse {
            extra: Default::default(),
            version: 1,
            protocol: provenant_fabric_runtime::hosts::OUTPUT_AUDIENCE_PROTOCOL,
            host: remote_host,
            project: locator.key.clone(),
            result: PeerResult::Output {
                extra: Default::default(),
                data: Box::new(OutputResult::Chunk {
                    peer: provenant_records::run::PeerGraphFields {
                        peer_origin_work_key: Some(origin.clone()),
                        ..Default::default()
                    },
                    length: Some(text.len() as u64),
                    planner_fallback: None,
                    extra: Default::default(),
                    target,
                    part: OutputPart::Result,
                    state: "succeeded".into(),
                    reason: None,
                    offset: 0,
                    next_offset: text.len() as u64,
                    eof: true,
                    digest,
                    bytes: OutputBytes::Utf8(text.clone()),
                }),
            },
        };
        std::fs::write(&response, serde_json::to_vec(&reply)?)?;
        let request = |label: &str, attempt_ref: Option<&str>| InputRequest {
            label: label.into(),
            attempt_ref: attempt_ref.map(str::to_owned),
            attempt_key: attempt_ref.map(|_| AttemptKey {
                extra: Default::default(),
                retry_generation: None,
                previous_attempt_ref: None,
                graph_id: "g".into(),
                node_id: label.into(),
                route_index: 0,
                attempt: 1,
            }),
            launch_actor: attempt_ref.map(|_| factory.context.identity.inbox.actor.to_string()),
            inline_findings: None,
            finding_prefix: None,
        };
        let key = AttemptKey {
            extra: Default::default(),
            retry_generation: None,
            previous_attempt_ref: None,
            graph_id: "g".into(),
            node_id: "consumer".into(),
            route_index: 0,
            attempt: 1,
        };
        let inputs = graph_inputs::materialise(
            &factory,
            WaitBudget::cli(factory.clock.mono_now(), 30)?,
            &CancelToken::new(),
            &key,
            &[
                request("review", Some(&format!("{remote_host}/{attempt}"))),
                request(
                    "offline",
                    Some(&format!(
                        "{}/{attempt}",
                        provenant_core::HostId::from_bytes([7; 16])
                    )),
                ),
                request("never-ran", None),
            ],
            16_384,
        );
        let MaterialisedInput::File { path, omitted, .. } = &inputs.entries[0] else {
            return Err(format!("{inputs:?}").into());
        };
        assert_eq!(std::fs::read_to_string(path)?, text);
        assert_eq!(*omitted, 0);
        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(inputs.index.as_ref().ok_or("input index")?)?)?;
        assert_eq!(index[0]["status"], "complete");
        assert_eq!(index[1]["status"], "unavailable");
        assert_eq!(
            index[1]["attempt_ref"],
            format!("{}/{attempt}", provenant_core::HostId::from_bytes([7; 16]))
        );
        assert_eq!(index[2]["label"], "never-ran");
        // Exercise the graph scheduler with the real staging adapter and a
        // fixture peer, including a consumer that reads its materialised file.
        use provenant_fabric_runtime::graph;
        struct Journal(Option<graph::GraphCheckpoint>);
        impl graph::GraphJournal for Journal {
            type Error = std::convert::Infallible;
            fn load(&mut self, _: &str) -> Result<Option<graph::GraphCheckpoint>, Self::Error> {
                Ok(self.0.clone())
            }
            fn save(&mut self, checkpoint: &graph::GraphCheckpoint) -> Result<(), Self::Error> {
                self.0 = Some(checkpoint.clone());
                Ok(())
            }
        }
        struct FixtureOwner<'a> {
            factory: &'a Factory,
            reference: String,
            expected: &'a str,
            offline: bool,
            consumed: bool,
        }
        impl graph::AttemptOwner for FixtureOwner<'_> {
            type Error = std::convert::Infallible;
            fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
                provenant_config::PortTable::builtin().worktree_layout
            }
            fn actor(&self) -> String {
                self.factory.context.identity.inbox.actor.to_string()
            }
            fn materialise_inputs(
                &mut self,
                key: &graph::AttemptKey,
                requests: &[graph::InputRequest],
                cap: usize,
            ) -> Option<graph::MaterialisedInputs> {
                Some(graph_inputs::materialise(
                    self.factory,
                    WaitBudget::cli(self.factory.clock.mono_now(), 30).unwrap(),
                    &CancelToken::new(),
                    key,
                    requests,
                    cap,
                ))
            }
            fn observe_or_start(
                &mut self,
                key: &graph::AttemptKey,
                node: graph::NodeInput<'_>,
                _: &graph::GraphRoute,
                _: graph::AccessMode,
                _: Option<&str>,
                _: graph::Replay<'_>,
            ) -> Result<graph::AttemptObservation, Self::Error> {
                let producer = key.node_id == "producer";
                if !producer {
                    self.consumed = true;
                    if self.offline {
                        assert!(node.prompt.contains("unavailable:"), "{}", node.prompt);
                    } else {
                        let file = node
                            .inputs_dir
                            .unwrap()
                            .join(graph_inputs::file_name("producer"));
                        assert_eq!(std::fs::read_to_string(file).unwrap(), self.expected);
                    }
                }
                let mut capture =
                    provenant_fabric_runtime::result_capture::ResultCapture::new(None);
                capture.push(b"bounded producer excerpt");
                Ok(graph::AttemptObservation::Terminal {
                    attempt_ref: producer.then(|| self.reference.clone()),
                    settlement_class: Some(provenant_records::run::SettlementClass::Completed),
                    outcome: graph::GraphAttemptOutcome::Succeeded,
                    launched: true,
                    result: Some(Box::new(capture.finish())),
                    result_warning: None,
                    result_path: None,
                    branch: None,
                    commit: None,
                    stop: None,
                    cause: None,
                })
            }
        }
        for offline in [false, true] {
            let document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
                "schema_version": 1, "graph_id": if offline { "offline-graph" } else { "remote-graph" },
                "nodes": [
                    {"id":"producer", "prompt":"produce", "access":"read_only", "route":{"adapter":"fixture", "model":"fixture/model"}},
                    {"id":"consumer", "prompt":"consume", "access":"read_only", "depends_on":["producer"], "inputs":[{"node":"producer", "outputs":["result"]}], "route":{"adapter":"fixture", "model":"fixture/model"}}
                ]
            }))?;
            let host = if offline {
                provenant_core::HostId::from_bytes([7; 16])
            } else {
                remote_host
            };
            if let PeerResult::Output { data, .. } = &mut reply.result
                && let OutputResult::Chunk { peer, .. } = data.as_mut()
            {
                peer.peer_origin_work_key = Some(provenant_records::WorkKey::new(
                    factory.context.identity.project,
                    document.graph_id.clone(),
                    "producer",
                    1,
                )?);
            }
            std::fs::write(&response, serde_json::to_vec(&reply)?)?;
            let mut owner = FixtureOwner {
                factory: &factory,
                reference: format!("{host}/{attempt}"),
                expected: &text,
                offline,
                consumed: false,
            };
            let run = graph::advance_with_budget(
                &document,
                &mut owner,
                &mut Journal(None),
                &Default::default(),
                &Default::default(),
            )?;
            assert!(run.checkpoint.successful());
            assert!(owner.consumed);
        }
        if let PeerResult::Output { data, .. } = &mut reply.result
            && let OutputResult::Chunk {
                peer,
                length,
                next_offset,
                eof,
                bytes,
                ..
            } = data.as_mut()
        {
            *length = Some(text.len() as u64);
            peer.peer_origin_work_key = Some(origin.clone());
            *next_offset = 5;
            *eof = false;
            *bytes = OutputBytes::Utf8(text[..5].into());
        }
        std::fs::write(&response, serde_json::to_vec(&reply)?)?;
        let capped = graph_inputs::materialise(
            &factory,
            WaitBudget::cli(factory.clock.mono_now(), 30)?,
            &CancelToken::new(),
            &key,
            &[request("review", Some(&format!("{remote_host}/{attempt}")))],
            5,
        );
        let MaterialisedInput::File {
            path,
            bytes,
            omitted,
            ..
        } = &capped.entries[0]
        else {
            return Err(format!("{capped:?}").into());
        };
        assert_eq!(*bytes, 5);
        assert_eq!(*omitted, (text.len() - 5) as u64);
        assert!(std::fs::read_to_string(path)?.starts_with("full "));
        let index: serde_json::Value = serde_json::from_slice(&std::fs::read(
            capped.index.as_ref().ok_or("capped index")?,
        )?)?;
        assert_eq!(index[0]["status"], "capped");
        assert_eq!(index[0]["attempt_ref"], format!("{remote_host}/{attempt}"));
        // Prove a later page is checked too, after a valid first page.
        let second_response = rig.root.join("second-response");
        let second_seen = rig.root.join("second-seen");
        let mut second: PeerResponse = serde_json::from_slice(&serde_json::to_vec(&reply)?)?;
        if let PeerResult::Output { data, .. } = &mut second.result
            && let OutputResult::Chunk {
                offset,
                next_offset,
                eof,
                bytes,
                ..
            } = data.as_mut()
        {
            *offset = 5;
            *next_offset = text.len() as u64;
            *eof = true;
            *bytes = OutputBytes::Utf8(text[5..].into());
        }
        std::fs::write(&second_response, serde_json::to_vec(&second)?)?;
        std::fs::write(
            &ssh,
            super::peer_tests::probing_ssh(
                &health,
                &format!(
                    "case \"$request\" in\n  *'\"offset\":5'*) touch '{}' ; cat '{}' ;;\n  *) cat '{}' ;;\nesac\n",
                    second_seen.display(),
                    second_response.display(),
                    response.display()
                ),
            ),
        )?;
        let paged = graph_inputs::materialise(
            &factory,
            WaitBudget::cli(factory.clock.mono_now(), 30)?,
            &CancelToken::new(),
            &key,
            &[request("review", Some(&format!("{remote_host}/{attempt}")))],
            16_384,
        );
        let MaterialisedInput::File { path, .. } = &paged.entries[0] else {
            return Err(format!("{paged:?}").into());
        };
        assert_eq!(std::fs::read_to_string(path)?, text);
        assert!(second_seen.exists());
        if let PeerResult::Output { data, .. } = &mut second.result
            && let OutputResult::Chunk { peer, .. } = data.as_mut()
        {
            peer.peer_origin_work_key = Some(origin.next_attempt().unwrap());
        }
        std::fs::write(&second_response, serde_json::to_vec(&second)?)?;
        let refused = graph_inputs::materialise(
            &factory,
            WaitBudget::cli(factory.clock.mono_now(), 30)?,
            &CancelToken::new(),
            &key,
            &[request("review", Some(&format!("{remote_host}/{attempt}")))],
            16_384,
        );
        assert!(matches!(
            refused.entries[0],
            MaterialisedInput::Unavailable { .. }
        ));
        let finding: graph::Finding = serde_json::from_value(
            serde_json::json!({"id":"ci-1","severity":"high","file":"","summary":"failed check","status":"open"}),
        )?;
        let inline = graph_inputs::materialise(
            &factory,
            WaitBudget::cli(factory.clock.mono_now(), 30)?,
            &CancelToken::new(),
            &key,
            &[InputRequest {
                label: "ci".into(),
                attempt_ref: None,
                attempt_key: None,
                launch_actor: None,
                inline_findings: Some(vec![finding]),
                finding_prefix: None,
            }],
            16_384,
        );
        let MaterialisedInput::File {
            path, omitted: 0, ..
        } = &inline.entries[0]
        else {
            return Err(format!("{inline:?}").into());
        };
        let inline_text = std::fs::read_to_string(path)?;
        assert!(inline_text.contains("```findings\n") && inline_text.contains("failed check"));
        assert!(
            matches!(&inputs.entries[1], MaterialisedInput::Unavailable { label, reason } if label == "offline" && reason.contains("result could not be read")),
            "{inputs:?}"
        );
        assert!(
            matches!(&inputs.entries[2], MaterialisedInput::Unavailable { label, reason } if label == "never-ran" && reason == "no attempt was recorded for it")
        );
        Ok(())
    }

    #[test]
    fn graph_status_shows_waiting_ci_checks_head_and_live_elapsed() {
        let checkpoint: provenant_fabric_runtime::graph::GraphCheckpoint =
            serde_json::from_value(serde_json::json!({
                "schema_version": 2,
                "graph_id": "delivery",
                "plan_digest": "digest",
                "nodes": [{
                    "id": "ci", "state": "running", "worktree": null, "attempts": [],
                    "ci": {
                        "state": "pending", "summary": "2 pending checks",
                        "head_sha": "abc123", "check_names": ["build", "tests"],
                        "elapsed_seconds": 10,
                        "first_observed_stamp": {
                            "boot_identity": "boot-a", "host_monotonic_micros": 1_000_000
                        }
                    }
                }]
            }))
            .unwrap();
        let mut display = checkpoint.clone();
        super::graph_status_elapsed(&mut display, "boot-a", 66_000_000);
        let run = super::graph_snapshot(display);
        let expected = "CI waiting elapsed=65s checks=build, tests head=abc123";
        assert!(super::graph_human(&run).contains(expected));
        let (summary, next) = super::graph_summary(&serde_json::to_value(&run).unwrap());
        assert_eq!(summary.lines[1], format!("ci running: {expected}"));
        assert_eq!(
            next.expect("a running graph offers a next step").argv,
            ["provenant", "status", "delivery"]
        );
        assert_eq!(checkpoint.nodes[0].ci.as_ref().unwrap().elapsed_seconds, 10);

        let mut nested = run.clone();
        let mut parent = nested.checkpoint.nodes[0].clone();
        parent.id = "deliver".into();
        parent.children = vec!["ci".into()];
        parent.ci = None;
        nested.checkpoint.nodes.push(parent);
        assert!(super::graph_human(&nested).contains(expected));

        for (boot, now) in [("boot-b", 66_000_000), ("boot-a", 0)] {
            let mut display = checkpoint.clone();
            super::graph_status_elapsed(&mut display, boot, now);
            assert_eq!(display.nodes[0].ci.as_ref().unwrap().elapsed_seconds, 10);
        }
        assert_eq!(
            super::graph_ci_waiting(0, std::iter::empty(), None),
            "CI waiting elapsed=0s checks=awaiting registration"
        );
    }

    #[test]
    fn graph_usage_maps_attempt_telemetry_and_prices() {
        fn usage_record(
            model: &str,
            usage: serde_json::Value,
            provider_ms: Option<u64>,
        ) -> provenant_records::run::AttemptRecord {
            use provenant_core::{AttemptId, Digest, ProjectId, WallTime};
            use serde_json::json;
            let now = WallTime::from_micros(1).unwrap();
            serde_json::from_value(json!({
                "schema_version": 1,
                "attempt_id": AttemptId::from_bytes([1; 16]),
                "project_id": ProjectId::from_bytes([3; 16]),
                "key": {"project": ProjectId::from_bytes([3; 16]), "graph": "graph-usage-test", "node": "node", "attempt": 1},
                "attempt_number": 1, "revision": 1, "generation": 0,
                "requested_route": {"kind":"model", "provider":"p", "model":model},
                "resolved_route": {"provider":"p", "model":model, "effort":null, "account_label":null},
                "authority_digest": Digest::from_bytes([5; 32]), "queued_at": now,
                "state": {"state":"terminal", "outcome":"lost", "exit_code":null, "finished_at":now, "reason":null},
                "provider_ms": provider_ms, "usage": usage, "read_only_writable": [],
                "protected_paths": [], "trace": {},
                "prompt": {"path":{"encoding":"utf8", "path":"prompt.txt"},
                    "digest": provenant_records::CanonicalV1::file_digest(b""), "bytes":0, "complete":true, "redacted":false}
            })).unwrap()
        }

        fn usage_prices() -> provenant_telemetry::PriceTable {
            let config = provenant_telemetry::ConfiguredPrices {
                schema_version: 1,
                id: "test".into(),
                reviewed_at: "2026-10-22".into(),
                units: "usd_microdollars_per_million_tokens".into(),
                max_review_age_days: None,
                discrepancy_threshold_bps: None,
                models: vec![provenant_telemetry::ConfiguredModel {
                    provider: "p".into(),
                    model: "priced".into(),
                    sources: vec!["test".into()],
                    billing: provenant_telemetry::BillingKind::Api,
                    zero_rate_verified: false,
                    effective_from: None,
                    effective_to: None,
                    openrouter_id: None,
                    litellm_id: None,
                    rates: provenant_telemetry::Rates {
                        uncached_input: Some(1_000_000),
                        cache_read: Some(2_000_000),
                        cache_write: Some(3_000_000),
                        output_excluding_reasoning: Some(4_000_000),
                    },
                }],
            };
            provenant_telemetry::validate_prices(&config).unwrap()
        }

        use serde_json::json;
        let prices = usage_prices();
        // Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
        // UsageRecord holds a typed `tokens` bucket; the old flat spellings are
        // forward-compatible extras and carry no usage semantics.
        let full = json!({"tokens":{"input":1_000_000, "cache_read":1_000_000,
            "cache_write":1_000_000, "output":1_000_000, "reasoning":1_000_000}});
        let result = super::graph_attempt_usage(
            usage_record("priced", full.clone(), Some(1001)),
            Some(&prices),
            None,
        );
        assert_eq!(result.tokens, Some(5_000_000));
        assert!(!result.tokens_partial);
        assert_eq!(result.cost_micro_usd, Some(14_000_000));
        assert!(!result.cost_partial);
        assert_eq!(result.wall_time_seconds, Some(2));
        assert_eq!(result.cost_unknown_reason, None);
        assert_eq!(result.extra["cache_read_tokens"], 1_000_000);
        assert_eq!(result.extra["input_tokens"], 3_000_000);
        assert_eq!(result.extra["outcome"], "lost");
        assert!(!result.extra.contains_key("queue_time_ms"));

        let mut labelled = usage_record("priced", full.clone(), Some(1));
        labelled.context = Some(provenant_records::run::WorkContext {
            tier: Some("principal".into()),
            template: Some("review.security".into()),
            ..Default::default()
        });
        labelled.observed_route = Some(provenant_records::run::RouteRecord {
            provider: Some("observed".into()),
            model: Some("actual".into()),
            effort: Some("high".into()),
            account_label: Some("private account".into()),
            ..Default::default()
        });
        labelled.queued_at = provenant_core::WallTime::from_micros(1_000_000).unwrap();
        labelled.started_at = Some(provenant_core::WallTime::from_micros(2_500_000).unwrap());
        if let provenant_records::run::AttemptState::Terminal {
            finished_at,
            reason,
            ..
        } = &mut labelled.state
        {
            *finished_at = provenant_core::WallTime::from_micros(5_000_001).unwrap();
            *reason = Some("private provider reason".into());
        }
        let facts = super::graph_attempt_usage(labelled, Some(&prices), None);
        assert_eq!(facts.wall_time_seconds, Some(3));
        assert_eq!(facts.extra["queue_time_ms"], 1500);
        assert_eq!(facts.extra["tier"], "principal");
        assert_eq!(facts.extra["template"], "review.security");
        let route = facts.resolved_route.as_ref().unwrap();
        assert_eq!(route.provider.as_deref(), Some("observed"));
        assert_eq!(route.model.as_deref(), Some("actual"));
        assert_eq!(route.effort.as_deref(), Some("high"));
        assert!(
            !serde_json::to_string(route)
                .unwrap()
                .contains("private account")
        );
        assert!(
            !serde_json::to_string(route)
                .unwrap()
                .contains("private provider reason")
        );

        // No provider reports reasoning apart from output, so its absence is
        // not partial usage.
        let without_reasoning = super::graph_attempt_usage(
            usage_record(
                "priced",
                json!({"tokens":{"input":1_000_000, "cache_read":1_000_000,
                    "cache_write":1_000_000, "output":1_000_000}}),
                Some(1000),
            ),
            Some(&prices),
            None,
        );
        assert!(!without_reasoning.tokens_partial);
        assert!(!without_reasoning.cost_partial);
        assert_eq!(without_reasoning.cost_micro_usd, Some(10_000_000));

        let partial = super::graph_attempt_usage(
            usage_record("priced", json!({"tokens":{"input":1_000_000}}), Some(1000)),
            Some(&prices),
            None,
        );
        assert_eq!(partial.tokens, Some(1_000_000));
        assert!(partial.tokens_partial);
        assert_eq!(partial.cost_micro_usd, Some(1_000_000));
        assert!(partial.cost_partial);
        assert_eq!(partial.wall_time_seconds, Some(1));

        let absent = super::graph_attempt_usage(
            usage_record("priced", json!({}), None),
            Some(&prices),
            None,
        );
        assert_eq!(absent.tokens, None);
        assert!(absent.tokens_partial);
        assert_eq!(absent.cost_micro_usd, None);
        assert!(absent.cost_partial);
        assert_eq!(absent.wall_time_seconds, None);

        let unpriced = super::graph_attempt_usage(
            usage_record("unpriced", full.clone(), Some(0)),
            Some(&prices),
            None,
        );
        assert_eq!(unpriced.tokens, Some(5_000_000));
        assert!(!unpriced.tokens_partial);
        assert_eq!(unpriced.cost_micro_usd, None);
        assert!(unpriced.cost_partial);
        assert_eq!(unpriced.wall_time_seconds, Some(0));

        let unavailable = super::graph_attempt_usage(
            usage_record("priced", full, None),
            None,
            Some("price table unavailable".into()),
        );
        assert_eq!(unavailable.cost_micro_usd, None);
        assert!(unavailable.cost_partial);
        assert_eq!(
            unavailable.cost_unknown_reason.as_deref(),
            Some("price table unavailable")
        );
    }

    #[test]
    fn graph_status_handles_pause_left_after_terminal_checkpoint() {
        use provenant_fabric_runtime::graph::{GraphCheckpoint, GraphStatus, NodeState};

        // This is the durable state if the process stops immediately after saving
        // the final terminal node, before advance clears the structural pause.
        let mut checkpoint: GraphCheckpoint = serde_json::from_value(serde_json::json!({
            "schema_version": 2,
            "graph_id": "graph",
            "plan_digest": "digest",
            "pause": {"cause": {"kind": "structural_limit"}, "reason": "node limit exceeded"},
            "nodes": [{"id": "one", "state": "succeeded", "worktree": null, "attempts": []}]
        }))
        .unwrap();
        let run = super::graph_snapshot(checkpoint.clone());
        assert_eq!(run.status, GraphStatus::Complete);
        assert!(run.checkpoint.pause.is_none());

        checkpoint.nodes[0].state = NodeState::Running;
        assert_eq!(
            super::graph_snapshot(checkpoint.clone()).status,
            GraphStatus::Paused
        );
        checkpoint.nodes[0].state = NodeState::Succeeded;
        checkpoint.nodes[0].expansion_pause = Some("fragment exceeds node bound".into());
        assert_eq!(
            super::graph_snapshot(checkpoint.clone()).status,
            GraphStatus::Paused
        );
        checkpoint.nodes[0].expansion_pause = None;
        checkpoint.delivery_required = true;
        assert_eq!(
            super::graph_snapshot(checkpoint.clone()).status,
            GraphStatus::Paused
        );
        checkpoint.cancelled = true;
        assert_eq!(
            super::graph_snapshot(checkpoint).status,
            GraphStatus::Cancelled
        );
    }

    #[test]
    fn graph_result_errors_produce_safe_specific_warnings() {
        use provenant_run::RunError;
        for (error, warning) in [
            (
                RunError::ArtifactMismatch(provenant_run::ArtifactProvenance {
                    check: provenant_run::ArtifactCheck::RecordedDigest,
                    artifact: "result.md".into(),
                    expected: None,
                    actual: None,
                }),
                "artifact digest or length does not match its record",
            ),
            (RunError::NotFound, "result artifact is missing"),
            (
                RunError::TooLarge { limit: 1 },
                "result artifact exceeds the byte limit",
            ),
            (
                RunError::Validation("output redaction failed"),
                "result artifact could not be verified",
            ),
        ] {
            assert_eq!(super::graph_result_warning(&error), warning);
        }
    }
    #[test]
    fn missing_graph_price_table_reports_its_path_and_failure() {
        let assets = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let reason = provenant_telemetry::prices_overlay::load(assets.path(), state.path(), None)
            .unwrap_err()
            .to_string();
        assert!(
            reason.contains(
                &assets
                    .path()
                    .join("config/telemetry-prices.toml")
                    .display()
                    .to_string()
            )
        );
        assert!(reason.contains("No such file") || reason.contains("not found"));
    }

    #[test]
    fn newer_graph_schemas_report_upgrade_required() {
        let document_error =
            super::decode_graph_document(br#"{"schema_version":3,"future_shape":true}"#)
                .unwrap_err();
        let decode_error = provenant_records::decode_v1::<serde_json::Value, _>(
            br#"{"schema_version":2,"future_shape":true}"#.as_slice(),
            provenant_records::Limits::default(),
        )
        .unwrap_err();
        let checkpoint_error = super::graph_journal_error(
            provenant_fabric_runtime::graph::JournalError::Decode(decode_error),
        );
        for (error, record_kind, expected_version) in [
            (document_error, "graph document schema", 3),
            (checkpoint_error, "graph checkpoint schema", 2),
        ] {
            assert_eq!(error.code(), "upgrade_required");
            let super::FacadeError::UpgradeRequired {
                reader_release,
                writer_release,
                record,
                version,
            } = error
            else {
                unreachable!()
            };
            assert_eq!(reader_release, env!("CARGO_PKG_VERSION"));
            assert_eq!(writer_release, "unknown");
            assert_eq!(record, record_kind);
            assert_eq!(version, expected_version);
        }
        assert_eq!(
            super::decode_graph_document(br#"{"schema_version":0}"#).unwrap_err(),
            super::FacadeError::invalid(
                provenant_fabric_runtime::coordination::facade::InvalidInputDetail::Schema
            )
        );
    }

    #[test]
    fn oversized_graph_checkpoint_is_refused_with_size_reason() {
        match super::graph_journal_error(provenant_fabric_runtime::graph::JournalError::TooLarge) {
            super::FacadeError::DispatchRefused { reason, .. } => {
                assert!(reason.contains("byte limit"))
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}

#[cfg(test)]
#[allow(unused_imports, dead_code)] // The custom worktree driver compiles without a test harness.
mod lane_timeout_tests {
    use super::lane_timeout;

    #[test]
    fn lane_timeout_is_node_deadline_capped_by_graph_timeout() {
        assert_eq!(lane_timeout(Some(120), 60), 60);
        assert_eq!(lane_timeout(Some(30), 60), 30);
    }
}

#[cfg(test)]
#[allow(
    dead_code,
    reason = "the custom worktree driver compiles helpers without libtest functions"
)]
mod retry_allowance_tests {
    use provenant_fabric_runtime::graph;
    struct PolicyOwner((u8, String));
    impl graph::AttemptOwner for PolicyOwner {
        type Error = std::convert::Infallible;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            "test".into()
        }
        fn retry_allowance(
            &self,
            _: &provenant_records::ExtraFields,
            _: &provenant_records::ExtraFields,
        ) -> Result<Option<(u8, String)>, Self::Error> {
            Ok(Some(self.0.clone()))
        }
        fn observe_or_start(
            &mut self,
            _: &graph::AttemptKey,
            _: graph::NodeInput<'_>,
            _: &graph::GraphRoute,
            _: graph::AccessMode,
            _: Option<&str>,
            _: graph::Replay<'_>,
        ) -> Result<graph::AttemptObservation, Self::Error> {
            Ok(graph::AttemptObservation::Terminal {
                attempt_ref: None,
                settlement_class: Some(provenant_records::run::SettlementClass::Completed),
                outcome: graph::GraphAttemptOutcome::Succeeded,
                launched: false,
                result: None,
                result_warning: None,
                result_path: None,
                branch: None,
                commit: None,
                stop: None,
                cause: None,
            })
        }
    }
    #[derive(Default)]
    struct Journal(Option<graph::GraphCheckpoint>);
    impl graph::GraphJournal for Journal {
        type Error = std::convert::Infallible;
        fn load(&mut self, _: &str) -> Result<Option<graph::GraphCheckpoint>, Self::Error> {
            Ok(self.0.clone())
        }
        fn save(&mut self, checkpoint: &graph::GraphCheckpoint) -> Result<(), Self::Error> {
            self.0 = Some(checkpoint.clone());
            Ok(())
        }
    }
    fn assert_display(policy: (u8, String)) -> Result<(), Box<dyn std::error::Error>> {
        let document = serde_json::from_value(
            serde_json::json!({"schema_version":1,"graph_id":"policy","nodes":[{"id":"read","prompt":"inspect","access":"read_only","route":{"alias":"junior"}}]}),
        )?;
        let run = graph::advance_with_budget(
            &document,
            &mut PolicyOwner(policy.clone()),
            &mut Journal::default(),
            &Default::default(),
            &Default::default(),
        )?;
        assert!(run.checkpoint.successful());
        let human = super::graph_human::graph_human_full(&run);
        assert!(
            human.contains(&format!(
                "settlement_retries={} origin={}",
                policy.0, policy.1
            )),
            "{human}"
        );
        Ok(())
    }
    #[test]
    fn graph_retry_allowance_resolves_default_host_preset_and_node_with_origin()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let mut inputs = provenant_core::RootInputs::new(root.join("home"), root.join("checkout"));
        inputs.state_dir = Some(root.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        std::fs::create_dir_all(roots.state.as_path())?;
        let empty = Default::default();
        assert_eq!(
            super::graph_retry_allowance(&empty, &empty, &roots),
            (2, "shipped_default".into())
        );
        std::fs::write(
            roots.state.as_path().join("config.toml"),
            "schema_version=1\n[domains.routing]\nsettlement_retries=4\n",
        )?;
        assert_eq!(
            super::graph_retry_allowance(&empty, &empty, &roots),
            (4, "host_config".into())
        );
        let preset = serde_json::from_value(serde_json::json!({"retry":{"retries":3}}))?;
        assert_eq!(
            super::graph_retry_allowance(&empty, &preset, &roots),
            (3, "preset".into())
        );
        let node = serde_json::from_value(serde_json::json!({"retry":{"retries":0}}))?;
        assert_eq!(
            super::graph_retry_allowance(&node, &preset, &roots),
            (0, "node".into())
        );
        let inherited = serde_json::from_value(serde_json::json!({"preset_retry":{"retries":0}}))?;
        assert_eq!(
            super::graph_retry_allowance(&inherited, &preset, &roots),
            (0, "preset".into())
        );
        for (node, graph) in [
            (&empty, &empty),
            (&empty, &preset),
            (&node, &preset),
            (&inherited, &preset),
        ] {
            assert_display(super::graph_retry_allowance(node, graph, &roots))?;
        }
        for retry in [
            serde_json::json!({"retries":-1}),
            serde_json::json!({"retries":33}),
            serde_json::json!({"retries":"two"}),
        ] {
            let invalid = serde_json::from_value(serde_json::json!({"retry":retry}))?;
            let (retries, origin) = super::graph_retry_allowance(&invalid, &empty, &roots);
            assert_eq!(retries, 4);
            assert!(origin.contains("ignored invalid retry.retries"), "{origin}");
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(unused_imports, dead_code)] // Included by the custom worktree driver without a test harness.
mod provisioned_writer_submission_tests {
    use super::*;
    use provenant_confinement::worktrees::{Occupancy, WorkerObserver};
    use provenant_fabric_runtime::graph::{self, GraphJournal};

    struct Free;
    impl WorkerObserver for Free {
        fn observe_roots(
            &self,
            roots: &[PathBuf],
        ) -> std::collections::BTreeMap<PathBuf, Occupancy> {
            roots
                .iter()
                .cloned()
                .map(|root| (root, Occupancy::Available))
                .collect()
        }
    }
    #[derive(Default)]
    struct Journal(Option<graph::GraphCheckpoint>);
    impl GraphJournal for Journal {
        type Error = std::convert::Infallible;
        fn load(&mut self, _: &str) -> Result<Option<graph::GraphCheckpoint>, Self::Error> {
            Ok(self.0.clone())
        }
        fn save(&mut self, checkpoint: &graph::GraphCheckpoint) -> Result<(), Self::Error> {
            self.0 = Some(checkpoint.clone());
            Ok(())
        }
    }

    #[test]
    fn provisioned_graph_writer_reaches_the_sealed_attempt_request()
    -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::provisioned_writer_submission_tests::provisioned_graph_writer_reaches_the_sealed_attempt_request",
        )? {
            return Ok(());
        }
        writer_continuation_fixture(false, false)
    }

    #[test]
    fn foreign_writer_continues_after_retry_and_replays_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::provisioned_writer_submission_tests::foreign_writer_continues_after_retry_and_replays_delivery",
        )? {
            return Ok(());
        }
        writer_continuation_fixture(true, false)
    }

    // Split from the retry case so each test provisions two repositories and
    // fits the per-test time budget (#2627).
    #[test]
    fn foreign_writer_continues_after_quota_limit_and_replays_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::provisioned_writer_submission_tests::foreign_writer_continues_after_quota_limit_and_replays_delivery",
        )? {
            return Ok(());
        }
        writer_continuation_fixture(true, true)
    }

    #[test]
    fn light_reader_pinned_to_writer_binds_snapshot_source()
    -> Result<(), Box<dyn std::error::Error>> {
        if super::peer_tests::host_test(
            "fabric::provisioned_writer_submission_tests::light_reader_pinned_to_writer_binds_snapshot_source",
        )? {
            return Ok(());
        }
        for condition in ["clean", "moved", "dirty", "untracked", "unpinned"] {
            let rig = crate::worktree_tests::repository()?;
            crate::worktree_tests::git(
                &rig,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    "reader-source",
                    ".worktrees/reader-source",
                ],
            )?;
            let source = rig.project.join(".worktrees/reader-source");
            std::fs::write(source.join("subject.txt"), "pinned writer content\n")?;
            crate::worktree_tests::git(
                &rig,
                &["-C", source.to_str().ok_or("source")?, "add", "subject.txt"],
            )?;
            crate::worktree_tests::git(
                &rig,
                &[
                    "-C",
                    source.to_str().ok_or("source")?,
                    "commit",
                    "-qm",
                    "writer subject",
                ],
            )?;
            let head = crate::worktree_tests::git(
                &rig,
                &["-C", source.to_str().ok_or("source")?, "rev-parse", "HEAD"],
            )?;
            if condition == "moved" || condition == "dirty" {
                std::fs::write(source.join("subject.txt"), "later content\n")?;
            }
            if condition == "moved" {
                crate::worktree_tests::git(
                    &rig,
                    &[
                        "-C",
                        source.to_str().ok_or("source")?,
                        "commit",
                        "-qam",
                        "later writer head",
                    ],
                )?;
            }
            if condition == "untracked" {
                std::fs::write(source.join("untracked.txt"), "later content\n")?;
            }
            let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
            let factory = Factory {
                context: Context::open(roots, &rig.home, &rig.project)?,
                project_attribution: false,
                clock: SystemClock,
                backoff: ThreadPause,
                executor: SystemExecutor::new(1)?,
                home: rig.home.clone(),
                cwd: rig.project.clone(),
                assets: rig.project.clone(),
                host_launch: None,
                workers: &Free,
            };
            let cancel = CancelToken::new();
            let mut owner = BoundGraphOwner {
                writer_launch_budget: None,
                admission_timeout: None,
                launch_warnings: Vec::new(),
                repo_facts: Default::default(),
                factory: &factory,
                integration_base: None,
                integration_branch: None,
                network: None,
                capability_overrides: Default::default(),
                exclude: Vec::new(),
                budget: WaitBudget::cli(factory.clock.mono_now(), 30)?,
                cancel: &cancel,
                prices: None,
                tick: false,
            };
            use graph::AttemptOwner;
            let key = graph::AttemptKey {
                extra: Default::default(),
                retry_generation: None,
                previous_attempt_ref: None,
                graph_id: "light-reader-source".into(),
                node_id: "reader".into(),
                route_index: 0,
                attempt: 1,
            };
            let spec = if condition == "unpinned" {
                serde_json::from_value(serde_json::json!({"directory": source}))?
            } else {
                serde_json::from_value(serde_json::json!({"preset":"light"}))?
            };
            let node = graph::NodeInput {
                writer_dirty_preflight: false,
                review_launch: false,
                require_skill_location: false,
                settlement_retries: Some(1),
                prior_attempts: &[],
                family_peers: &[],
                context: provenant_records::run::WorkContext {
                    graph_id: Some(key.graph_id.clone()),
                    node_id: Some(key.node_id.clone()),
                    attempt: Some(key.attempt),
                    ..Default::default()
                },
                read_roots: &[],
                attachments: &[],
                worktree: None,
                fixture: None,
                fixture_bytes: None,
                capabilities: None,
                capability_sources: None,
                attempt: Some(&spec),
                distinct_from_attempts: &[],
                require_distinct: false,
                source_commit: (condition != "unpinned").then_some(head.as_str()),
                review_base: None,
                title: "reader",
                prompt: "review the pinned writer",
                required_verdict: None,
                deadline_seconds: None,
                inputs_dir: None,
            };
            let route = serde_json::from_value(serde_json::json!({"alias":"senior"}))?;
            let actor = owner.actor();
            let replay = graph::Replay {
                delivery: None,
                branch: None,
                fast_forward_only: false,
                stored_ref: None,
                launch_actor: &actor,
            };
            // The graph supplies its writer's bound checkout separately from the
            // read-only node definition. Seal through the real submission owner.
            let observation = provenant_cli::run::with_deferred_provider_launch(|| {
                owner.observe_or_start(
                    &key,
                    node,
                    &route,
                    graph::AccessMode::ReadOnly,
                    source.to_str(),
                    replay,
                )
            })?;
            let graph::AttemptObservation::Pending {
                attempt_ref: Some(reference),
                ..
            } = observation
            else {
                return Err(
                    format!("{condition}: expected sealed attempt: {observation:?}").into(),
                );
            };
            let (_, id) = reference.split_once('/').ok_or("attempt reference")?;
            let binary = BinaryRunOwner {
                factory: &factory,
                allow_remote: false,
                actor: None,
                chair: None,
            };
            let store = binary.store(&cancel)?;
            let call = binary.call(&cancel);
            let record = store.record(id.parse()?, &call)?;
            let request = store.request(record.attempt_id, &call)?;
            let task = &request.task;
            if condition != "unpinned" {
                assert_eq!(task.head.as_deref(), Some(head.as_str()), "{condition}");
            }
            assert_eq!(
                task.access.source_root.as_deref(),
                Some(source.as_path()),
                "{condition}"
            );
            assert!(task.access.source_identity.is_some(), "{condition}");
            assert_eq!(
                task.access.source_live,
                condition == "unpinned",
                "{condition}"
            );
            assert!(task.writer.is_none(), "{condition}");
        }
        Ok(())
    }

    fn writer_continuation_fixture(
        foreign: bool,
        quota: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rig = crate::worktree_tests::repository()?;
        let mut head = crate::worktree_tests::git(&rig, &["rev-parse", "HEAD"])?;
        let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
        let factory = Factory {
            context: Context::open(roots, &rig.home, &rig.project)?,
            project_attribution: false,
            clock: SystemClock,
            backoff: ThreadPause,
            executor: SystemExecutor::new(1)?,
            home: rig.home.clone(),
            cwd: rig.project.clone(),
            assets: rig.project.clone(),
            host_launch: None,
            workers: &Free,
        };
        let other = foreign
            .then(crate::worktree_tests::repository)
            .transpose()?;
        let writer_project = other.as_ref().unwrap_or(&rig);
        if foreign {
            crate::worktree_tests::git(
                writer_project,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    "topic/fix",
                    ".worktrees/topic-fix",
                ],
            )?;
        }
        if foreign {
            head = crate::worktree_tests::git(writer_project, &["rev-parse", "HEAD"])?;
        }
        let writer_path = writer_project.project.join(".worktrees/topic-fix");
        let mut document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":2, "graph_id":"provision-and-seal", "nodes":[{
                "id":"writer", "access":"worktree_write", "worktree":".worktrees/topic-fix",
                "attempt":{"new_worktree":{"branch":"topic/fix","base":"HEAD"}},
                "prompt":"repair the parser", "route":{"alias":"senior"},
                "template":"implement.fix", "parent_node":"planner"
            }]
        }))?;
        if foreign {
            document.nodes[0].worktree =
                Some(writer_path.to_str().ok_or("writer path")?.to_owned());
            document.nodes[0].attempt = None;
            document.nodes[0].delivery = Some(provenant_records::run::DeliveryMode::None);
            document.nodes[0]
                .extra
                .insert("retry".into(), serde_json::json!({"retries":1}));
        }
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), 30)?;
        let mut owner = BoundGraphOwner {
            writer_launch_budget: None,
            admission_timeout: None,
            launch_warnings: Vec::new(),
            repo_facts: Default::default(),
            factory: &factory,
            integration_base: None,
            integration_branch: None,
            network: None,
            capability_overrides: Default::default(),
            exclude: Vec::new(),
            budget,
            cancel: &cancel,
            prices: None,
            tick: false,
        };
        let mut journal = Journal::default();
        // Persist the real sealed attempt without launching a provider process.
        let result = provenant_cli::run::with_deferred_provider_launch(|| {
            graph::advance_with_budget(
                &document,
                &mut owner,
                &mut journal,
                &provenant_fabric_runtime::config::GraphLimits::default(),
                &provenant_fabric_runtime::config::GraphBudget::default(),
            )
        })?;
        let progress = &result.checkpoint.nodes[0];
        assert_eq!(progress.source_commit.as_deref(), Some(head.as_str()));
        let attempt = progress.attempts.first().ok_or("graph attempt missing")?;
        let reference = attempt
            .attempt_ref
            .as_deref()
            .ok_or("sealed attempt reference missing")?;
        let (_, id) = reference.split_once('/').ok_or("attempt reference")?;
        let binary = BinaryRunOwner {
            factory: &factory,
            allow_remote: false,
            actor: None,
            chair: None,
        };
        let store = binary.store(&cancel)?;
        let call = binary.call(&cancel);
        let record = store.record(id.parse()?, &call)?;
        let request = store.request(record.attempt_id, &call)?;
        let task = &request.task;
        assert_eq!(
            task.writer
                .as_ref()
                .ok_or("sealed writer missing")?
                .worktree,
            writer_path
        );
        assert_eq!(
            task.context
                .as_ref()
                .and_then(|context| context.graph_id.as_deref()),
            Some("provision-and-seal")
        );
        assert_eq!(task.head.as_deref(), Some(head.as_str()));

        // Complete the admitted attempt through the real RunStore publication
        // owner. No AttemptRecord or AttemptFact is assembled by this test.
        let started =
            provenant_core::WallTime::from_micros(record.queued_at.as_micros() + 1_500_000)?;
        let finished = provenant_core::WallTime::from_micros(started.as_micros() + 3_000_000)?;
        use provenant_records::custody::Scope;
        use provenant_supervisor::custody::{
            ExitObservation, PublicationState, SettlementEvidence,
        };
        let exit = ExitObservation {
            launch_refusal: None,
            publication: PublicationState::Durable,
            scope: Scope {
                attempt: record.attempt_id,
                generation: record.generation,
            },
            termination: Some(provenant_os::exec::Termination::Exit(0)),
            never_spawned: false,
            stop_reason: None,
            delivered_signals: Vec::new(),
            reaped: Vec::new(),
            omitted_reaped: 0,
            spared: Vec::new(),
            cancel_delivered_before_exit: None,
            provider_identity_conflict: false,
            provider_identity_evidence_incomplete: false,
            provider_identity_eof_fragment: false,
            omitted_spared: 0,
            warnings: Vec::new(),
            omitted_warnings: 0,
            terminal_observed: false,
            unresolved_cleanup: false,
            unresolved_pids: Vec::new(),
            settlement_evidence: SettlementEvidence::DarwinCensusAndCustodyLease,
            stdout: Default::default(),
            stderr: Default::default(),
        };
        let directory =
            provenant_os::fs::Directory::open_anchor(&rig.state.join("attempts").join(id))?;
        drop(directory.try_lock(
            std::ffi::OsStr::new("custody.lock"),
            provenant_os::fs::LockMode::Exclusive,
        )?);
        let mut sealed_exit = serde_json::to_value(&exit)?;
        let object = sealed_exit.as_object_mut().ok_or("exit object")?;
        object.remove("publication");
        object.insert("schema_version".into(), 1.into());
        for (name, value) in [
            ("process-exit.json", sealed_exit),
            (
                "writer-terminal.json",
                serde_json::json!({"schema_version":1,"head":head,"protected_paths":[]}),
            ),
        ] {
            directory
                .atomic_write(
                    std::ffi::OsStr::new(name),
                    ".fixture-",
                    &serde_json::to_vec(&value)?,
                    provenant_os::fs::PublishMode::NoReplace,
                )?
                .require_durable()?;
        }
        let route = provenant_run::RouteRecord {
            provider: Some("fixture".into()),
            model: Some("fixture/model".into()),
            ..Default::default()
        };
        let outcome = if quota {
            provenant_records::run::Outcome::QuotaLimited
        } else {
            provenant_records::run::Outcome::Succeeded
        };
        let fact = provenant_records::settlement::classify::settle(
            &provenant_records::settlement::SettlementEvidence::fixture(
                provenant_records::settlement::LaneRole::Reader,
                outcome,
                None,
            ),
        );
        store.publish_terminal(
            record.attempt_id,
            record.revision,
            &provenant_run::TerminalPublication {
                fact,
                evidence: None,
                started_at: Some(started),
                finished_at: finished,
                provider_ms: Some(1000),
                result: "OK",
                redacted: false,
                resolved_route: Some(route.clone()),
                applied_route: Some(route.clone()),
                observed_route: Some(route),
                usage: provenant_records::run::UsageRecord {
                    tokens: provenant_records::Tokens {
                        input: Some(20),
                        cache_read: Some(60),
                        cache_write: Some(0),
                        output: Some(20),
                        ..provenant_records::Tokens::default()
                    },
                    ..Default::default()
                },
                session: None,
            },
            &exit,
            &call,
        )?;
        use provenant_run::AttemptReader as _;
        let fact = store.attempt(record.attempt_id, &call)?;
        assert_eq!(fact.tier.as_deref(), Some("senior"));
        assert_eq!(fact.template.as_deref(), Some("implement.fix"));
        assert_eq!(fact.parent_node.as_deref(), Some("planner"));
        assert_eq!(fact.usage.cache_read, Some(60));
        assert_eq!(fact.usage.uncached_input, Some(20));
        assert_eq!(fact.usage.output_excluding_reasoning, Some(20));
        assert_eq!(fact.slot_wait_ms, Some(1500));
        assert_eq!(
            fact.finished_at.as_micros() - fact.started_at.ok_or("start")?.as_micros(),
            3_000_000
        );
        assert_eq!(
            fact.terminal_state,
            if quota {
                provenant_records::run::Outcome::QuotaLimited
            } else {
                provenant_records::run::Outcome::Succeeded
            }
        );
        use graph::AttemptOwner as _;
        let usage = owner.usage(reference)?;
        assert_eq!(usage.tokens, Some(100));
        assert_eq!(usage.wall_time_seconds, Some(3));
        assert_eq!(usage.extra["queue_time_ms"], 1500);
        assert_eq!(usage.extra["cache_read_tokens"], 60);
        assert_eq!(usage.extra["tier"], "senior");
        assert_eq!(usage.extra["template"], "implement.fix");
        assert_eq!(
            usage.extra["outcome"],
            if quota { "quota_limited" } else { "succeeded" }
        );
        if foreign {
            let advance = |owner: &mut BoundGraphOwner<'_>, journal: &mut Journal| {
                provenant_cli::run::with_deferred_provider_launch(|| {
                    graph::advance_with_budget(
                        &document,
                        owner,
                        journal,
                        &Default::default(),
                        &Default::default(),
                    )
                })
            };
            let mut continued = advance(&mut owner, &mut journal)
                .map_err(|error| format!("observe terminal / quota continuation: {error:?}"))?;
            if !quota {
                graph::patch::retry_node(
                    &mut graph::patch::LiveGraph {
                        document: &document,
                        checkpoint: &mut continued.checkpoint,
                    },
                    "writer",
                    None,
                    &graph::patch::PatchContext {
                        catalogue: None,
                        library: &graph::template::TemplateLibrary::bundled(),
                        resolvers: &Default::default(),

                        journal: None,
                        limits: &Default::default(),

                        worktree_layout: provenant_config::PortTable::builtin().worktree_layout,
                    },
                )?;
                journal.save(&continued.checkpoint)?;
                continued = advance(&mut owner, &mut journal)
                    .map_err(|error| format!("retry continuation: {error:?}"))?;
            }
            let node = &continued.checkpoint.nodes[0];
            let successor = node.attempts.last().ok_or("successor")?;
            assert_eq!(
                successor.key.previous_attempt_ref.as_deref(),
                Some(reference),
                "{node:?}"
            );
            let successor_ref = successor
                .attempt_ref
                .clone()
                .ok_or_else(|| format!("successor missing: {node:?}"))?;
            assert_ne!(successor_ref, reference);
            let successor_id = successor_ref
                .split_once('/')
                .ok_or("successor reference")?
                .1
                .parse()?;
            let next = store.record(successor_id, &call)?;
            let next_request = store.request(next.attempt_id, &call)?;
            assert_eq!(next_request.task.writer, task.writer);
            assert_eq!(
                next_request
                    .task
                    .context
                    .as_ref()
                    .and_then(|context| context.writer_predecessor),
                Some(record.attempt_id)
            );
            assert_eq!(
                next_request.task.source_head.as_deref(),
                Some(head.as_str())
            );
            // Simulate a lost checkpoint reply: accepted delivery must resolve
            // the foreign checkout again and observe the same sealed operation.
            store.refuse_queued(
                next.attempt_id,
                "fixture settles accepted continuation",
                &call,
            )?;
            let mut replay = continued.checkpoint;
            replay.nodes[0]
                .attempts
                .last_mut()
                .ok_or("replay attempt")?
                .attempt_ref = None;
            journal.save(&replay)?;
            let replayed = advance(&mut owner, &mut journal)
                .map_err(|error| format!("accepted delivery replay: {error:?}"))?;
            assert_eq!(
                replayed.checkpoint.nodes[0]
                    .attempts
                    .last()
                    .and_then(|attempt| attempt.attempt_ref.as_deref()),
                Some(successor_ref.as_str())
            );
            assert_eq!(store.request(next.attempt_id, &call)?, next_request);
        }
        Ok(())
    }
}

#[cfg(test)]
mod graph_rest_tests {
    use super::graph_execution::not_due_visit;
    use provenant_core::{DurationMicros, WallTime};

    #[test]
    fn a_not_due_graph_waits_for_its_wake_at() {
        let now = WallTime::from_micros(1_000_000).unwrap();
        let wake_at = now
            .checked_add(DurationMicros::from_seconds(60).unwrap())
            .unwrap();
        let mut checkpoint: provenant_fabric_runtime::graph::GraphCheckpoint =
            serde_json::from_value(serde_json::json!({
                "schema_version": 1,
                "graph_id": "not-due",
                "plan_digest": "digest",
                "nodes": [],
            }))
            .unwrap();
        assert_eq!(not_due_visit(&checkpoint, now), crate::tick::Visit::Nothing);
        checkpoint.wake_at = Some(wake_at);
        assert_eq!(
            not_due_visit(&checkpoint, now),
            crate::tick::Visit::StuckUntil(wake_at)
        );
        checkpoint.wake_at = Some(now);
        assert_eq!(not_due_visit(&checkpoint, now), crate::tick::Visit::Nothing);
        checkpoint.cancelled = true;
        checkpoint.wake_at = Some(wake_at);
        assert_eq!(not_due_visit(&checkpoint, now), crate::tick::Visit::Stuck);
    }
}
