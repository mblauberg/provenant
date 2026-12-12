#[cfg(test)]
#[allow(unused_imports)] // The custom worktree driver compiles without a test harness.
#[path = "peer_output_projection_tests.rs"]
mod output_projection_tests;

#[cfg(test)]
mod host_aggregate_tests {
    use super::*;
    use provenant_records::Outcome;
    use serde_json::json;

    #[test]
    fn host_all_aggregates_and_marks_unreachable_partial() {
        let result = aggregate_host_readings(
            "status",
            vec![
                ("studio".into(), HostResult::Ok(json!({"count": 3}))),
                ("laptop".into(), HostResult::Unreachable),
            ],
        );
        assert_eq!(result.status, Outcome::Unavailable);
        assert!(result.data.partial);
        assert_eq!(result.data.hosts.len(), 2);
        assert_eq!(result.data.hosts[0].host, "studio");
        assert_eq!(result.data.hosts[1].status, Outcome::Unavailable);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.warnings[0].code.as_ref(), PEER_UNREACHABLE.as_str());
        assert_eq!(
            host_sections(&result.data),
            "studio: Ok count=3\nlaptop: Unavailable PEER_UNREACHABLE"
        );
    }

    /// #4135: retire folds through the one host aggregate, keeping one
    /// section per host and marking a mixed fan-out partial.
    #[test]
    fn retire_aggregates_one_section_per_host_and_marks_partial() {
        let local = provenant_records::CommandResult::new(
            "retire",
            Outcome::Ok,
            json!({"kind": "graph", "id": "g", "archive": "/state/retired/g"}),
        );
        let result = aggregate_host_readings(
            "retire",
            vec![
                (
                    "local".into(),
                    HostResult::Command {
                        status: local.status,
                        data: local.data,
                        error: None,
                        warnings: local.warnings,
                        next: local.next,
                    },
                ),
                ("studio".into(), HostResult::Unreachable),
            ],
        );
        assert_eq!(result.data.hosts.len(), 2);
        assert_eq!(result.data.hosts[0].host, "local");
        assert_eq!(result.data.hosts[0].status, Outcome::Ok);
        assert!(result.data.partial);
        assert_eq!(result.warnings[0].code.as_ref(), PEER_UNREACHABLE.as_str());
    }

    #[test]
    fn all_hosts_unreachable_is_unavailable_without_partial() {
        let result = aggregate_host_readings(
            "gc",
            vec![
                ("studio".into(), HostResult::Unreachable),
                ("laptop".into(), HostResult::Unreachable),
            ],
        );
        assert_eq!(result.status, Outcome::Unavailable);
        assert!(!result.data.partial);
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn unreachable_status_is_worst_even_when_a_reachable_host_failed() {
        let result = aggregate_host_readings(
            "gc",
            vec![
                ("studio".into(), HostResult::Ok(json!({"ok": true}))),
                ("laptop".into(), HostResult::Failed("no space".into())),
                ("desk".into(), HostResult::Unreachable),
            ],
        );
        assert_eq!(result.status, Outcome::Unavailable);
        assert!(result.data.partial);
        assert_eq!(result.warnings.len(), 1);
    }

    #[test]
    fn transport_failures_are_unreachable_but_refusals_are_host_errors() {
        assert!(matches!(
            host_result_from_peer(Err::<serde_json::Value, _>(
                provenant_cli::fabric::PeerFailure {
                    error: Box::new(provenant_fabric_runtime::coordination::facade::FacadeError::HomeUnavailable),
                    detail: Some("peer is unavailable".into()),
                }
            )),
            HostResult::Unreachable
        ));
        assert!(matches!(
            host_result_from_peer(Err::<serde_json::Value, _>(
                provenant_cli::fabric::PeerFailure {
                    error: Box::new(provenant_fabric_runtime::coordination::facade::FacadeError::DispatchRefused {
                        reason: "refused".into(), disk: None, fact: None,
                    }),
                    detail: None,
                }
            )),
            HostResult::Command {
                status: Outcome::Refused,
                ..
            }
        ));
        assert!(matches!(
            host_result_from_peer(Ok(json!({"ok": true}))),
            HostResult::Ok(_)
        ));
    }
}

#[cfg(test)]
#[allow(unused_imports)] // The custom worktree driver compiles without a test harness.
#[path = "peer_console_tree_tests.rs"]
mod console_tree_tests;

#[cfg(test)]
mod peer_settlement_projection_tests {
    use super::super::owner::peer_root_settled_attempt;

    fn subtree(status: &str, attempts: serde_json::Value) -> provenant_records::run::PeerGraphSubtree {
        serde_json::from_value(serde_json::json!({
            "status": status,
            "outcome": "succeeded",
            "next_node": null,
            "checkpoint": {
                "schema_version": 1,
                "graph_id": "peer-graph",
                "plan_digest": "digest",
                "cancelled": false,
                "nodes": [{
                    "id": "root",
                    "state": "succeeded",
                    "worktree": null,
                    "attempts": attempts,
                }],
            },
        }))
        .expect("peer subtree fixture")
    }

    fn host() -> provenant_core::HostId {
        provenant_core::HostId::from_bytes([2; 16])
    }

    fn attempt(attempt: u32, id: char, state: &str, outcome: &str) -> serde_json::Value {
        serde_json::json!({
            "launched": true,
            "key": {"graph_id": "peer-graph", "node_id": "root", "route_index": 0, "attempt": attempt},
            "route": {},
            "state": state,
            "attempt_ref": format!("{}/{}", host(), id.to_string().repeat(32)),
            "outcome": outcome,
            "launch_actor": "chair",
        })
    }

    /// A drained receiver graph owns its root's retries: the origin settles on
    /// the root's latest terminal attempt, not the first attempt it submitted.
    #[test]
    fn a_drained_subtree_settles_on_the_root_latest_terminal_attempt() {
        // Attempts are oldest first, as the receiver's checkpoint projects
        // them; the latest terminal attempt is the last one.
        let drained = subtree(
            "complete",
            serde_json::json!([
                attempt(1, 'a', "terminal", "usage_limited"),
                attempt(2, 'b', "terminal", "succeeded"),
            ]),
        );
        let (target, reference) = peer_root_settled_attempt(&drained, "root").expect("settled");
        assert_eq!(reference, format!("{}/{}", host(), "b".repeat(32)));
        assert_eq!(target.attempt.to_string(), "b".repeat(32));
        assert_eq!(target.host, Some(host()));
    }

    #[test]
    fn an_unfinished_subtree_has_no_settled_root_attempt() {
        let running = subtree(
            "pending",
            serde_json::json!([attempt(1, 'a', "running", "succeeded")]),
        );
        assert!(peer_root_settled_attempt(&running, "root").is_none());
        let no_terminal = subtree(
            "complete",
            serde_json::json!([attempt(1, 'a', "running", "succeeded")]),
        );
        assert!(peer_root_settled_attempt(&no_terminal, "root").is_none());
    }
}

#[cfg(test)]
mod peer_project_root_tests {

    #[test]
    fn peer_refusal_precedes_binding_writes_and_holds_bare_common_metadata()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::*;
        use provenant_core::RootInputs;

        fn git(cwd: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
            provenant_os::fixture::run_git(cwd, args)?;
            Ok(())
        }

        // Spec: docs/specs/run-git.md#project-layout-ownership
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let home = base.join("home");
        let assets = base.join("assets");
        let source = base.join("source");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&assets)?;
        std::fs::create_dir_all(&source)?;
        git(&source, &["init", "-q", "--initial-branch=main"])?;
        git(&source, &["config", "user.name", "Fixture"])?;
        git(
            &source,
            &["config", "user.email", "fixture@example.invalid"],
        )?;
        std::fs::write(source.join("README.md"), "bare root boundary fixture\n")?;
        git(&source, &["add", "README.md"])?;
        git(&source, &["commit", "-qm", "initial"])?;

        for name in ["bare-store", ".git"] {
            let parent = base.join(name.replace('.', "dot"));
            std::fs::create_dir_all(&parent)?;
            let common = parent.join(name);
            git(
                &base,
                &[
                    "clone",
                    "--bare",
                    "-q",
                    source.to_str().ok_or("source path")?,
                    common.to_str().ok_or("common path")?,
                ],
            )?;
            let state = common.join("state");
            std::fs::create_dir_all(&state)?;
            std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
            let mut inputs = RootInputs::new(home.clone(), assets.clone());
            inputs.state_dir = Some(state.clone());
            inputs.workspaces.push(home.clone());
            let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
            let globals = provenant_cli::Globals {
                state_dir: Some(state.clone()),
                ..Default::default()
            };

            assert!(!state.join("projects").exists());
            assert!(!state.join("host-id").exists());
            let refusal = prepare_peer_project_roots(
                &globals,
                roots,
                &common,
                false,
                crate::roots::Product::Optional,
            );
            assert!(refusal.is_err(), "state under {common:?} was admitted");
            assert!(!state.join("projects").exists());
            assert!(!state.join("host-id").exists());
        }

        let plain = base.join("plain-project");
        std::fs::create_dir_all(&plain)?;
        git(&plain, &["init", "-q", "--initial-branch=main"])?;
        let common = plain.join(".git");
        let state = plain.join("state");
        std::fs::create_dir_all(&state)?;
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let mut inputs = RootInputs::new(home, assets);
        inputs.state_dir = Some(state.clone());
        inputs.workspaces.push(base.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let globals = provenant_cli::Globals {
            state_dir: Some(state.clone()),
            ..Default::default()
        };
        let (roots, binding) = prepare_peer_project_roots(
            &globals,
            roots,
            &common,
            false,
            crate::roots::Product::Optional,
        )?;
        assert_eq!(binding.common_dir(), common);
        assert!(roots.state.as_path().join("projects").is_dir());
        assert!(roots.state.as_path().join("host-id").is_file());
        Ok(())
    }
}
