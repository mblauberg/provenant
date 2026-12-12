#[test]
fn retained_state_copy_leaves_nothing_when_refused() -> Result<(), Box<dyn std::error::Error>> {
    const LIMIT: u64 = 1 << 20;
    let limits = StateLimits {
        bytes: LIMIT,
        ..RETAINED_STATE
    };
    let temp = tempfile::tempdir()?;
    let base = std::fs::canonicalize(temp.path())?;
    let source = base.join("candidate-0");
    std::fs::create_dir_all(source.join("sessions.lock"))?;
    std::fs::write(source.join("sessions.lock/rollout.jsonl"), "turn")?;
    std::fs::write(source.join("keep"), "lane")?;
    // A lock-named partial, which ordinary removal refuses.
    std::fs::File::create(source.join("Cargo.lock"))?.set_len(64 * LIMIT)?;
    // Like a launch, the destination is an empty candidate directory.
    let state = base.join("provider-state");
    let copied = state.join("candidate-0");
    std::fs::create_dir_all(&copied)?;
    let error = copy_state_within(&source, &copied, limits, false).unwrap_err();
    assert!(error.contains("domains.run.continuation_copy_limit_bytes"));
    assert!(error.contains(&LIMIT.to_string()));
    let names = |path: &Path| -> std::io::Result<Vec<_>> {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect()
    };
    assert_eq!(names(&state)?, ["candidate-0"], "no staging survives");
    assert!(names(&copied)?.is_empty(), "no partial output survives");
    std::fs::remove_file(source.join("Cargo.lock"))?;
    copy_state_within(&source, &copied, limits, false)?;
    assert_eq!(names(&state)?, ["candidate-0"]);
    assert_eq!(
        std::fs::read_to_string(copied.join("sessions.lock/rollout.jsonl"))?,
        "turn"
    );
    Ok(())
}

#[test]
fn session_search_reports_its_spent_entry_budget() -> Result<(), Box<dyn std::error::Error>> {
    let limits = StateLimits {
        entries: 4,
        ..RETAINED_STATE
    };
    let temp = tempfile::tempdir()?;
    let state = std::fs::canonicalize(temp.path())?;
    std::fs::create_dir_all(state.join("candidate-0/sessions"))?;
    for name in ["1", "2", "3"] {
        std::fs::write(state.join("candidate-0/sessions").join(name), "lane")?;
    }
    // An unfinished search is not a missing session.
    assert_eq!(
        find_session_state_within(&state, "fixture-session", limits),
        Err(SearchExhausted::Entries)
    );
    std::fs::remove_file(state.join("candidate-0/sessions/3"))?;
    assert_eq!(
        find_session_state_within(&state, "fixture-session", limits),
        Ok(None)
    );
    Ok(())
}

// No unprivileged test can mount a filesystem inside a temporary tree, so
// this runs the walk as if its anchor sat on another device.
#[test]
fn retained_state_copy_refuses_a_filesystem_boundary() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let base = std::fs::canonicalize(temp.path())?;
    let source = base.join("candidate-0");
    std::fs::create_dir_all(source.join("sessions"))?;
    std::fs::create_dir(base.join("copy"))?;
    let (from, to) = (
        Directory::open_anchor(&source)?,
        Directory::open_anchor(&base.join("copy"))?,
    );
    let mut budget = Budget {
        entries: RETAINED_STATE.entries,
        bytes: RETAINED_STATE.bytes,
        device: from.metadata()?.device ^ 1,
        lane_access: None,
        enforcement: &Default::default(),
    };
    let opened = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = std::rc::Rc::clone(&opened);
    BEFORE_OPEN.set(Some(Box::new(move |_| seen.set(true))));
    let result = copy_tree(&from, &to, RETAINED_STATE.depth, &mut budget, true, false);
    BEFORE_OPEN.set(None);
    assert!(matches!(result, Err(CopyRefusal::CrossDevice)));
    assert!(!opened.get(), "a mount point is refused before its open");
    assert!(!base.join("copy/sessions").exists());
    Ok(())
}

#[test]
fn codex_rollout_is_found_in_the_launched_candidate() -> Result<(), Box<dyn std::error::Error>> {
    for native in [false, true] {
        let temp = tempfile::tempdir()?;
        let base = temp.path().join("provider-state");
        let candidate = base.join("candidate-1");
        let thread = "01234567-89ab-cdef-0123-456789abcdef";
        let home = if native {
            temp.path().join("selected-account")
        } else {
            candidate.clone()
        };
        let route = codex_resolved_route("gpt-6-luna", Some("selected-account-key"));
        let day = home.join("sessions/2026/10/24");
        std::fs::create_dir_all(base.join("candidate-0"))?;
        std::fs::create_dir_all(&candidate)?;
        std::fs::create_dir_all(&day)?;
        if native {
            // Host metadata uses its own explicit root, independently of
            // adapter setup's scratch-only file authority. Replay is idempotent.
            for _ in 0..2 {
                write_native_session_location(&base, &home, &route)?;
            }
        }
        // Candidate-local bytes cannot redirect host observation.
        std::fs::write(
            candidate.join("native-session-location.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "provider": "codex",
                "model": "gpt-6-luna",
                "account_key": "selected-account-key",
                "root": provenant_records::StructuredPathWire::from_path(
                    std::path::Path::new("/unrelated-home")
                )?,
            }))?,
        )?;
        std::fs::write(
            day.join(format!("rollout-2026-10-24T00-00-00-{thread}.jsonl")),
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":thread}}),
                serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6-luna","effort":"low"}}),
            ),
        )?;
        let route_record = codex_route_record("gpt-6-luna", Some("selected-account-key"));
        assert_eq!(
            observe_codex_rollout(&base, thread, &route_record, native)?.model,
            "gpt-6-luna"
        );
        assert!(observe_codex_rollout(&base, "another-thread", &route_record, native).is_err());
        if native {
            // Two fallback candidates can launch against the same login home.
            write_native_session_location(&base, &home, &route)?;
            assert_eq!(
                observe_codex_rollout(&base, thread, &route_record, native)?.model,
                "gpt-6-luna"
            );
            let wrong_model = codex_route_record("other-model", Some("selected-account-key"));
            assert!(observe_codex_rollout(&base, thread, &wrong_model, native).is_err());
            assert!(
                find_native_codex_rollout(
                    &base,
                    thread,
                    "gpt-6-luna",
                    Some("selected-account-key"),
                    Some(candidate.as_path()),
                )
                .is_err()
            );
        }
        // Independent homes that claim the same thread remain ambiguous.
        let other = base.join("candidate-0");
        let other_day = other.join("sessions/2026/10/24");
        std::fs::create_dir_all(&other_day)?;
        std::fs::copy(
            day.join(format!("rollout-2026-10-24T00-00-00-{thread}.jsonl")),
            other_day.join(format!("rollout-2026-10-24T00-00-00-{thread}.jsonl")),
        )?;
        if native {
            let other_home = temp.path().join("other-native-account");
            let other_native_day = other_home.join("sessions/2026/10/24");
            std::fs::create_dir_all(&other_native_day)?;
            std::fs::copy(
                day.join(format!("rollout-2026-10-24T00-00-00-{thread}.jsonl")),
                other_native_day.join(format!("rollout-2026-10-24T00-00-00-{thread}.jsonl")),
            )?;
            let other_route = codex_resolved_route("gpt-6-luna", Some("other-account"));
            write_native_session_location(&base, &other_home, &other_route)?;
            assert!(matches!(
                observe_codex_rollout(&base, thread, &route_record, true),
                Err(provenant_providers::ProviderError::IdentityMismatch)
            ));
            let other_route_record = codex_route_record("gpt-6-luna", Some("other-account"));
            assert!(observe_codex_rollout(&base, thread, &other_route_record, true).is_ok());
        } else {
            assert!(matches!(
                observe_codex_rollout(&base, thread, &route_record, native),
                Err(provenant_providers::ProviderError::IdentityMismatch)
            ));
        }
    }
    Ok(())
}

fn codex_resolved_route(
    model: &str,
    account_key: Option<&str>,
) -> provenant_records::ResolvedRoute {
    provenant_records::ResolvedRoute {
        selection_context: Default::default(),
        diagnostics: Default::default(),
        user_skills: true,
        access: Default::default(),
        extra: Default::default(),
        adapter: "codex".into(),
        model: model.into(),
        effort: None,
        catalogue_revision: "fixture".into(),
        account_key: account_key.map(str::to_owned),
        host: "fixture".into(),
        alternatives: Default::default(),
        exclusions: Vec::new(),
        eligibility: provenant_records::RouteEligibility::Eligible,
        readiness: provenant_records::RouteReadiness::Ready {
            availability_warning: None,
            extra: Default::default(),
            availability_ref: "fixture".into(),
            expires_unix_seconds: 100,
        },
        confidentiality: provenant_records::RouteConfidentiality {
            extra: Default::default(),
            evidence_ref: "fixture".into(),
        },
        pool_selection: None,
    }
}

fn codex_route_record(model: &str, account_key: Option<&str>) -> run::RouteRecord {
    run::RouteRecord {
        provider: Some("codex".into()),
        model: Some(format!("codex/{model}")),
        account_key: account_key.map(str::to_owned),
        ..Default::default()
    }
}

#[test]
// Spec: docs/specs/fabric.md#session-ready-steering
fn native_session_location_round_trip_is_bound_to_route_and_account()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_core::{AttemptId, Digest};

    let temp = tempfile::tempdir()?;
    let state_root = temp.path().join("state");
    let attempt_id = AttemptId::from_bytes([8; 16]);
    let provider_state = state_root
        .join("attempts")
        .join(attempt_id.to_string())
        .join("provider-state");
    let home = temp.path().join("native-home");
    std::fs::create_dir_all(provider_state.join("candidate-0"))?;
    let mut route = codex_resolved_route("fixture-model", Some("selected-account-key"));
    route.adapter = "agy".into();
    write_native_session_location(&provider_state, &home, &route)?;

    assert_eq!(
        native_session_location_for_route(
            &provider_state,
            "agy",
            "fixture-model",
            Some("selected-account-key"),
        )?,
        home
    );
    assert!(matches!(
        native_session_location_for_route(
            &provider_state,
            "agy",
            "fixture-model",
            Some("different-account"),
        ),
        Err(NativeSessionLocationError::Mismatch(_))
    ));
    assert!(matches!(
        native_session_location_for_route(
            &provider_state,
            "agy",
            "other-model",
            Some("selected-account-key"),
        ),
        Err(NativeSessionLocationError::Mismatch(_))
    ));

    let prior: run::AttemptRecord = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "attempt_id": attempt_id,
        "key": {"project": "0123456789abcdef0123456789abcdef", "graph": "fixture", "node": "node", "attempt": 1},
        "project_id": "0123456789abcdef0123456789abcdef",
        "attempt_number": 1, "revision": 1, "generation": 0,
        "requested_route": {"kind": "model", "provider": "agy", "model": "fixture-model"},
        "applied_route": {"provider": "agy", "model": "agy/fixture-model", "account_key": "selected-account-key", "sandbox": {"effective": false}},
        "authority_digest": Digest::from_bytes([0; 32]), "read_only_writable": [], "protected_paths": [], "trace": {},
        "session": "fixture-session", "queued_at": "2026-10-25T00:00:00.000000Z",
        "state": {"state": "queued"}, "usage": {},
        "prompt": {"path": {"encoding": "utf8", "path": "prompt.txt"}, "digest": provenant_records::FileDigest::from_bytes([0; 32]), "bytes": 0, "complete": true, "redacted": false}
    }))?;
    verify_native_continuation(&prior, &route, &home, &state_root)?;
    let wrong_home = temp.path().join("different-home");
    assert!(matches!(
        verify_native_continuation(&prior, &route, &wrong_home, &state_root),
        Err(ContinuationError::NativeSessionLocation(
            NativeSessionLocationError::Mismatch(_)
        ))
    ));
    let mut other_account = route.clone();
    other_account.account_key = Some("other-account".into());
    assert!(matches!(
        verify_native_continuation(&prior, &other_account, &home, &state_root),
        Err(ContinuationError::RouteMismatch(_))
    ));
    Ok(())
}

#[test]
// Spec: docs/specs/fabric.md#session-ready-steering
fn native_codex_observation_uses_launch_selected_home_without_registered_account()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let provider_state = temp.path().join("provider-state");
    let candidate = provider_state.join("candidate-0");
    let home = temp.path().join("discovered-codex-home");
    let session = "fixture-local-session";
    let day = home.join("sessions/2026/11/16");
    std::fs::create_dir_all(&candidate)?;
    std::fs::create_dir_all(&day)?;
    let route = codex_resolved_route("gpt-6-luna", None);
    write_native_session_location(&provider_state, &home, &route)?;
    std::fs::write(
        day.join(format!("rollout-2026-11-16T00-00-00-{session}.jsonl")),
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":session}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6-luna"}}),
        ),
    )?;

    let route = codex_route_record("gpt-6-luna", None);
    assert_eq!(
        observe_codex_rollout(&provider_state, session, &route, true)?.model,
        "gpt-6-luna"
    );
    Ok(())
}

#[test]
// Spec: docs/specs/fabric.md#session-ready-steering
fn codex_terminal_observation_uses_final_route_bound_native_home()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let provider_state = temp.path().join("provider-state");
    std::fs::create_dir_all(&provider_state)?;
    let session = "same-session-id-in-two-accounts";
    let home_a = temp.path().join("account-a");
    let home_b = temp.path().join("account-b");
    for home in [&home_a, &home_b] {
        let day = home.join("sessions/2026/11/16");
        std::fs::create_dir_all(&day)?;
        std::fs::write(
            day.join(format!("rollout-2026-11-16T00-00-00-{session}.jsonl")),
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":session}}),
                serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6-luna"}}),
            ),
        )?;
    }

    let route_a = codex_resolved_route("gpt-6-luna", Some("account-a"));
    let record_a = codex_route_record("gpt-6-luna", Some("account-a"));
    write_native_session_location(&provider_state, &home_a, &route_a)?;
    assert_eq!(
        observe_codex_rollout(&provider_state, session, &record_a, true)?.model,
        "gpt-6-luna"
    );

    // A later prepared fallback candidate owns the one selector. The sealed
    // applied route then picks its root without reading another account's
    // matching session ID or model.
    let route_b = codex_resolved_route("gpt-6-luna", Some("account-b"));
    let record_b = codex_route_record("gpt-6-luna", Some("account-b"));
    write_native_session_location(&provider_state, &home_b, &route_b)?;
    assert!(matches!(
        observe_codex_rollout(&provider_state, session, &record_a, true),
        Err(provenant_providers::ProviderError::IdentityMismatch)
    ));
    assert_eq!(
        observe_codex_rollout(&provider_state, session, &record_b, true)?.model,
        "gpt-6-luna"
    );
    Ok(())
}

#[test]
// Spec: docs/specs/fabric.md#session-ready-steering
fn native_codex_continuation_uses_the_bound_account_home_without_copying_it()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_core::{AttemptId, Digest};
    use provenant_records::diagnostic::{
        ContinuationField as F, ContinuationIssue as I, ContinuationRule as R,
    };

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let state = base.join("state");
    let attempt_id = AttemptId::from_bytes([7; 16]);
    let provider_state = state
        .join("attempts")
        .join(attempt_id.to_string())
        .join("provider-state");
    std::fs::create_dir_all(provider_state.join("candidate-0"))?;
    let native_home = base.join("registered-codex-home");
    let session = "fixture-session-71";
    let session_day = native_home.join("sessions/2026/11/16");
    std::fs::create_dir_all(&session_day)?;
    let rollout = session_day.join(format!("rollout-2026-11-16T00-00-00-{session}.jsonl"));
    std::fs::write(
        &rollout,
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":session}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6-luna"}}),
        ),
    )?;
    std::fs::write(
        native_home.join("auth.json"),
        "account credential remains in place",
    )?;
    let unrelated_session = "another-session";
    std::fs::write(
        session_day.join(format!(
            "rollout-2026-11-16T00-00-01-{unrelated_session}.jsonl"
        )),
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":unrelated_session}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"other-model"}}),
        ),
    )?;
    let route = codex_resolved_route("gpt-6-luna", Some("selected-account-key"));
    write_native_session_location(&provider_state, &native_home, &route)?;

    let prior: run::AttemptRecord = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "attempt_id": attempt_id,
        "key": {"project": "0123456789abcdef0123456789abcdef", "graph": "fixture", "node": "node", "attempt": 1},
        "project_id": "0123456789abcdef0123456789abcdef",
        "attempt_number": 1, "revision": 1, "generation": 0,
        "requested_route": {"kind": "model", "provider": "codex", "model": "gpt-6-luna"},
        "applied_route": {"provider": "codex", "model": "codex/gpt-6-luna", "account_key": "selected-account-key", "sandbox": {"effective": false}},
        "authority_digest": Digest::from_bytes([0; 32]), "read_only_writable": [], "protected_paths": [], "trace": {},
        "session": session, "queued_at": "2026-10-25T00:00:00.000000Z",
        "state": {"state": "queued"}, "usage": {},
        "prompt": {"path": {"encoding": "utf8", "path": "prompt.txt"}, "digest": provenant_records::FileDigest::from_bytes([0; 32]), "bytes": 0, "complete": true, "redacted": false}
    }))?;
    let child_state = base.join("child/provider-state/candidate-0");
    std::fs::create_dir_all(&child_state)?;
    let continuation = continuation_for_policy(
        &prior,
        &route,
        "fixture",
        ContinuationState {
            state_root: &state,
            config_root: &state,
            private_state: &child_state,
            lane_access: None,
        },
        &provenant_records::policy::Policy::default(),
        None,
    )?;
    assert_eq!(continuation.session(), session);
    verify_native_continuation(&prior, &route, &native_home, &state)?;
    assert_eq!(
        std::fs::read_dir(&child_state)?.count(),
        0,
        "the native account home is reused directly, not copied into child state"
    );
    assert!(native_home.join("auth.json").exists());
    assert!(rollout.exists());
    assert!(
        session_day
            .join(format!(
                "rollout-2026-11-16T00-00-01-{unrelated_session}.jsonl"
            ))
            .exists()
    );

    std::fs::write(
        &rollout,
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":session}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"other-model"}}),
        ),
    )?;
    let wrong_session_model =
        verify_native_continuation(&prior, &route, &native_home, &state).unwrap_err();
    let guard = wrong_session_model.guard().ok_or("typed model refusal")?;
    assert_eq!(guard.field, F::Model);
    assert_eq!(guard.issue, I::Mismatch);
    assert_eq!(guard.rule, R::NativeSession);
    for (body, issue) in [
        (
            format!(
                "{}\n{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":session}}),
                serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6-luna"}}),
                serde_json::json!({"type":"turn_context","payload":{"model":"other-model"}}),
            ),
            I::Mismatch,
        ),
        (
            serde_json::json!({"type":"session_meta","payload":{}}).to_string(),
            I::Invalid,
        ),
    ] {
        std::fs::write(&rollout, body)?;
        let error = verify_native_continuation(&prior, &route, &native_home, &state).unwrap_err();
        let guard = error.guard().ok_or("typed rollout refusal")?;
        assert_eq!(guard.field, F::Rollout);
        assert_eq!(guard.issue, issue);
    }
    // A large retained rollout is unavailable for verification, not evidence
    // that a particular session or model field changed. Sparse allocation
    // reaches the reader's size boundary without a large fixture payload.
    std::fs::File::create(&rollout)?
        .set_len(provenant_providers::codex_rollout::MAX_ROLLOUT_BYTES + 1)?;
    let oversized = verify_native_continuation(&prior, &route, &native_home, &state).unwrap_err();
    let guard = oversized.guard().ok_or("typed oversized rollout refusal")?;
    assert_eq!(guard.rule, R::NativeSession);
    assert_eq!(guard.field, F::Rollout);
    assert_eq!(guard.issue, I::Unavailable);
    std::fs::write(
        &rollout,
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":session}}),
            serde_json::json!({"type":"turn_context","payload":{"model":"gpt-6-luna"}}),
        ),
    )?;

    let wrong_home = base.join("different-account-home");
    let refusal = verify_native_continuation(&prior, &route, &wrong_home, &state).unwrap_err();
    let guard = refusal.guard().ok_or("typed home refusal")?;
    assert_eq!(guard.field, F::NativeHome);
    assert_eq!(guard.issue, I::Mismatch);
    assert!(!refusal.to_string().contains(session));

    for field in [F::Provider, F::Model, F::Account, F::Effort] {
        let mut changed = route.clone();
        match field {
            F::Provider => changed.adapter = "other".into(),
            F::Model => changed.model = "other".into(),
            F::Account => changed.account_key = Some("other".into()),
            F::Effort => changed.effort = Some("high".into()),
            _ => unreachable!(),
        }
        let error = continuation_for_policy(
            &prior,
            &changed,
            "fixture",
            ContinuationState {
                state_root: &state,
                config_root: &state,
                private_state: &child_state,
                lane_access: None,
            },
            &Default::default(),
            None,
        )
        .unwrap_err();
        let guard = error.guard().ok_or("typed route refusal")?;
        assert_eq!(guard.field, field);
        assert_eq!(guard.rule, R::RetainedRoute);
    }

    std::fs::remove_file(&rollout)?;
    let missing = verify_native_continuation(&prior, &route, &native_home, &state).unwrap_err();
    assert!(matches!(
        missing,
        ContinuationError::NativeSessionUnavailable
    ));
    Ok(())
}

#[test]
fn explicit_write_root_keeps_read_only_git_authority() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let source = root.join("source");
    std::fs::create_dir(&source)?;
    let write = root.join("write");
    std::fs::create_dir(&write)?;
    let access = run::LaneAccessRequest {
        write_roots: vec![write.clone()],
        ..Default::default()
    };
    let request = confinement_request(
        ProjectId::parse("0123456789abcdef0123456789abcdef")?,
        ConfinementRoots {
            host_roots: None,
            cwd: &source,
            home: &root,
            state: Path::new("/fixture-host-state"),
            credential_roots: &provenant_core::CredentialRoots::default(),
            github_roots: &[],
            protected_worktrees: &[],
            scratch: &root,
            private_state: &root,
            assets: &root,
            prompt_file: None,
        },
        None,
        &access,
        &Default::default(),
        "codex",
        false,
        InventoryContext::Sandboxed,
    )?;
    assert!(matches!(request.permissions.mode, AccessMode::ReadOnly));
    assert_eq!(request.permissions.write_roots[0].path, write);
    Ok(())
}

#[test]
fn launch_policy_binds_mandatory_aliases_and_all_network_ceilings()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    let source = root.join("source");
    let state = root.join("state");
    let relocated = root.join("relocated-identity");
    let gh = root.join("relocated-gh");
    let credential_target = root.join("credential-target");
    let mut credential_roots = provenant_core::CredentialRoots::for_home(&home);
    credential_roots.add(
        relocated.clone(),
        provenant_core::CredentialScope::Subtree,
        "fixture relocated account",
        provenant_core::CredentialKind::Store,
    );
    for path in [&home, &source, &state, &relocated, &gh, &credential_target] {
        std::fs::create_dir(path)?;
    }
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    std::os::unix::fs::symlink(&credential_target, home.join(".ssh"))?;
    let subtree = |path: &Path| PathGrant {
        path: path.to_owned(),
        scope: PathScope::Subtree,
    };
    for ceiling in [
        NetworkAccess::Provider,
        NetworkAccess::Local,
        NetworkAccess::Open,
    ] {
        let config = provenant_confinement::run_config::RunConfig {
            host_policy: Some(serde_json::from_value(
                serde_json::json!({"network": ceiling, "deny_read": ["/Users"], "deny_write": ["/home"]}),
            )?),
            ..Default::default()
        };
        for requested in [
            NetworkAccess::Provider,
            NetworkAccess::Local,
            NetworkAccess::Open,
        ] {
            let access = run::LaneAccessRequest {
                network: Some(requested),
                ..Default::default()
            };
            let request = confinement_request(
                ProjectId::from_bytes([1; 16]),
                ConfinementRoots {
                    host_roots: None,
                    cwd: &source,
                    home: &home,
                    state: &state,
                    credential_roots: &credential_roots,
                    github_roots: &[subtree(&gh)],
                    protected_worktrees: &[],
                    scratch: &root.join("scratch"),
                    private_state: &root.join("private"),
                    assets: &root.join("assets"),
                    prompt_file: None,
                },
                None,
                &access,
                &config,
                "codex",
                false,
                InventoryContext::Sandboxed,
            )?;
            let policy = request
                .permissions
                .policy
                .as_ref()
                .ok_or("missing launch policy")?;
            let expected = match (ceiling, requested) {
                (NetworkAccess::Provider, _) | (_, NetworkAccess::Provider) => {
                    NetworkAccess::Provider
                }
                (NetworkAccess::Local, _) | (_, NetworkAccess::Local) => NetworkAccess::Local,
                _ => NetworkAccess::Open,
            };
            assert_eq!(request.permissions.network, expected);
            assert_eq!(policy.mandatory().state().path, state);
            for credential in [
                &relocated,
                &credential_target,
                &home.join(".ssh"),
                &home.join(".claude.json"),
            ] {
                assert!(
                    policy
                        .mandatory()
                        .credentials()
                        .iter()
                        .any(|root| &root.path == credential)
                );
            }
            assert!(policy.mandatory().github().contains(&subtree(&gh)));
            let plan = ConfinedPlan::new(request)?;
            let mut profile = provenant_confinement::permissions::ProviderProfileSpec {
                confinement:
                    provenant_confinement::permissions::ResolvedConfinementPolicy::default()
                        .without_credentials(),
                ..Default::default()
            };
            assert!(!github_auth_permitted(&plan, &profile));
            profile.confinement =
                provenant_confinement::permissions::ResolvedConfinementPolicy::default().offline();
            assert!(!github_auth_permitted(&plan, &profile));
        }
    }
    Ok(())
}

// Spec: docs/specs/supervisor.md#plans-refuse-unsafe-roots
#[test]
fn launch_credential_inventory_includes_unselected_and_host_sealed_stores()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(home.join(".agy-unselected"))?;
    let skills = home.join(".gemini/skills");
    let nested_account = skills.join("unselected-account");
    std::fs::create_dir_all(&nested_account)?;
    let registered_alias = root.join("registered-alias");
    std::os::unix::fs::symlink(&nested_account, &registered_alias)?;
    let settings: provenant_providers::accounts::Settings = serde_json::from_value(
        serde_json::json!({
            "entries": {
                "unselected": {"adapter":"codex", "label":"unselected", "key":"unselected", "directory":root.join("registered"), "directories":[root.join("other-registration")]},
                "claude": {"adapter":"claude", "label":"claude", "key":"claude", "directory":root.join("claude"), "directories":[root.join("other-claude")]},
                "nested": {"adapter":"claude", "label":"nested", "key":"nested", "directory":nested_account, "directories":[registered_alias]}
            }
        }),
    )?;
    let mut host = run::HostLaunchContext::from_environment(
        &root.join("state"),
        &root.join("source"),
        "/usr/bin/git".into(),
    );
    host.credential_roots = vec![
        provenant_core::CredentialDeclaration {
            inventory: provenant_core::CredentialInventory::Unknown,
            root: provenant_core::CredentialRoot {
                path: root.join("relocated-xdg/opencode"),
                scope: provenant_core::CredentialScope::Subtree,
                source: "fixture XDG_DATA_HOME".into(),
                kind: provenant_core::CredentialKind::Store,
            },
        },
        provenant_core::CredentialDeclaration {
            inventory: provenant_core::CredentialInventory::Unknown,
            root: provenant_core::CredentialRoot {
                path: root.join("agent/socket"),
                scope: provenant_core::CredentialScope::Exact,
                source: "fixture SSH_AUTH_SOCK".into(),
                kind: provenant_core::CredentialKind::Store,
            },
        },
    ];
    host.default_account_directories = [("codex".into(), root.join("default-codex"))].into();
    // Claude's relocated state is sealed as a credential declaration, rather
    // than a default account directory. Use the same owner as host admission.
    host.credential_roots.extend(
        provenant_confinement::permissions::host_credential_declarations(|name| {
            (name == "CLAUDE_CONFIG_DIR").then(|| skills.join("default-claude").into_os_string())
        }),
    );
    host.provider_path_environment = [
        (
            "XDG_DATA_HOME".into(),
            root.join("relocated-xdg").into_os_string(),
        ),
        (
            "SSH_AUTH_SOCK".into(),
            root.join("agent/socket").into_os_string(),
        ),
    ]
    .into();
    // Custody encoding retains these host inputs across a cleared guardian
    // environment and through another generation of child launches.
    let host: run::HostLaunchContext = serde_json::from_slice(&serde_json::to_vec(&host)?)?;
    let registry = Registry {
        host: Some(&host),
        ..Default::default()
    };
    let inventory = credential_roots(
        &registry,
        &home,
        &settings,
        &[],
        None,
        &provenant_records::policy::Policy::default(),
    )?;
    assert!(
        inventory
            .skill_entry_refusal(&skills.join("SKILL.md"), &skills)
            .is_none()
    );
    for path in [
        registered_alias.join("auth"),
        nested_account.join("auth"),
        skills.join("unselected-account.json"),
        skills.join("default-claude.json"),
    ] {
        assert!(
            inventory.skill_entry_refusal(&path, &skills).is_some(),
            "unselected credential admitted: {}",
            path.display()
        );
    }
    for path in [
        skills.join("unselected-account.json"),
        skills.join("default-claude.json"),
    ] {
        assert!(inventory.entries().iter().any(
            |entry| entry.path == path && entry.scope == provenant_core::CredentialScope::Exact
        ));
    }

    assert!(inventory.entries().iter().any(|entry| {
        entry.path == root.join("agent/socket")
            && entry.scope == provenant_core::CredentialScope::Exact
    }));
    assert!(
        !inventory
            .entries()
            .iter()
            .any(|entry| entry.path == root.join("agent"))
    );
    for path in [
        root.join("registered"),
        root.join("other-registration"),
        root.join("default-codex"),
        root.join("relocated-xdg/opencode"),
    ] {
        assert!(inventory.entries().iter().any(|root| root.path == path));
    }
    assert_eq!(
        host_provider_var(&registry, "XDG_DATA_HOME"),
        Some(root.join("relocated-xdg").into_os_string())
    );
    assert_eq!(host_provider_var(&registry, "GH_CONFIG_DIR"), None);
    assert_eq!(
        lane_provider_var(
            &registry,
            "SSH_AUTH_SOCK",
            provenant_records::LaneAccess::Host
        ),
        Some(root.join("agent/socket").into_os_string())
    );
    assert_eq!(
        lane_provider_var(
            &registry,
            "SSH_AUTH_SOCK",
            provenant_records::LaneAccess::Isolated
        ),
        None
    );
    let mut inputs = provenant_core::RootInputs::new(home.clone(), root.join("source"));
    inputs.state_dir = Some(root.join("state"));
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let sibling = root.join("claude.json");
    let sibling_target = root.join("outside-claude-profile");
    std::fs::File::create(&sibling_target)?;
    std::os::unix::fs::symlink(&sibling_target, &sibling)?;
    let mandatory = provenant_confinement::permissions::MandatoryRoots::for_host(
        &roots,
        &home,
        &root.join("source"),
        inventory.entries(),
        &[],
        &[],
    )?;
    for path in [sibling, sibling_target, root.join("other-claude.json")] {
        assert!(
            mandatory.credentials().contains(
                &(PathGrant {
                    path,
                    scope: PathScope::Exact
                })
                .into()
            )
        );
    }
    assert!(
        mandatory.credentials().contains(
            &(PathGrant {
                path: root.join("agent/socket"),
                scope: PathScope::Exact,
            })
            .into()
        )
    );
    // A path-shaped provider directory is protected only when declared.
    assert!(
        !mandatory
            .credentials()
            .iter()
            .any(|entry| entry.path == home.join(".agy-unselected"))
    );

    Ok(())
}

// Spec: docs/specs/supervisor.md#plans-refuse-unsafe-roots
// Spec: docs/specs/run-git.md#project-layout-ownership
#[test]
fn launch_inventory_protects_owned_worktrees_in_another_registered_project()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_confinement::worktrees::{WorktreeOrigin, WorktreeOwner};
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    let source = root.join("source");
    let state = root.join("state");
    let foreign_project = root.join("other-project");
    let wrong_project = root.join("wrong-project");
    let metadata = root.join("metadata");
    let foreign_common = metadata.join("external.git");
    let foreign = root.join("external-owned-checkout");
    let unowned = root.join("unowned");
    for path in [
        &home,
        &source,
        &state,
        &foreign_project,
        &wrong_project,
        &metadata,
    ] {
        std::fs::create_dir_all(path)?;
    }
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let init = provenant_os::fixture::git_command()
        .args(["init", "--quiet", "--separate-git-dir"])
        .arg(&foreign_common)
        .arg(&foreign_project)
        .output()?;
    assert!(
        init.status.success(),
        "separate Git directory init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    provenant_os::fixture::run_git(&wrong_project, &["init", "-q"])?;
    provenant_os::fixture::run_git(
        &foreign_project,
        &["commit", "--allow-empty", "-qm", "fixture"],
    )?;
    let foreign_arg = foreign.to_string_lossy();
    let unowned_arg = unowned.to_string_lossy();
    provenant_os::fixture::run_git(
        &foreign_project,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            foreign_arg.as_ref(),
            "HEAD",
        ],
    )?;
    provenant_os::fixture::run_git(
        &foreign_project,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            unowned_arg.as_ref(),
            "HEAD",
        ],
    )?;
    let mut project_ports = provenant_config::PortTable::builtin();
    project_ports.worktree_layout.roots = vec![PathBuf::from("project-writers")];
    project_ports.worktree_layout.default = PathBuf::from("project-writers/<branch>");
    std::fs::create_dir(foreign_project.join(".provenant"))?;
    std::fs::write(
        foreign_project.join(provenant_config::PORTS_CONFIG),
        serde_json::to_vec(&project_ports)?,
    )?;
    let mut unrelated_ports = provenant_config::PortTable::builtin();
    unrelated_ports.worktree_layout.roots = vec![PathBuf::from("unrelated-writers")];
    unrelated_ports.worktree_layout.default = PathBuf::from("unrelated-writers/<branch>");
    std::fs::create_dir(metadata.join(".provenant"))?;
    std::fs::write(
        metadata.join(provenant_config::PORTS_CONFIG),
        serde_json::to_vec(&unrelated_ports)?,
    )?;
    let mut inputs = provenant_core::RootInputs::new(home.clone(), source.clone());
    inputs.state_dir = Some(state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let utility = provenant_confinement::UtilityRuntime::read_only(&git, &state)?;
    let location = utility
        .project_location(
            &executor,
            &foreign_project,
            provenant_confinement::UtilityBudget::bounded(std::time::Duration::from_secs(5))?,
            &provenant_core::CancelToken::new(),
        )?
        .location;
    assert_eq!(location.common_dir(), foreign_common);
    let binding = provenant_config::bind_project(&roots, location.clone())?;
    let stale = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::from_verified_primary_checkout(
            &foreign_common,
            &wrong_project,
        )?,
    )?;
    assert_eq!(stale.project_id(), binding.project_id());
    let layout_environment = [
        ("HOME", "/nonexistent"),
        ("XDG_CONFIG_HOME", "/nonexistent"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_SYSTEM", "/dev/null"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("LC_ALL", "C"),
    ]
    .map(|(key, value)| (key.into(), value.into()));
    let stale_layout = provenant_confinement::worktrees::project_layout_for_binding(
        &executor,
        &stale,
        &git,
        &layout_environment,
        std::time::Duration::from_secs(5),
        &provenant_core::CancelToken::new(),
    );
    assert!(matches!(
        stale_layout,
        Err(provenant_confinement::worktrees::WorktreeError::ProjectLayoutUnresolved)
    ));
    let linked_hint = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::from_verified_primary_checkout(
            &foreign_common,
            &foreign,
        )?,
    )?;
    let linked_layout = provenant_confinement::worktrees::project_layout_for_binding(
        &executor,
        &linked_hint,
        &git,
        &layout_environment,
        std::time::Duration::from_secs(5),
        &provenant_core::CancelToken::new(),
    );
    assert!(matches!(
        linked_layout,
        Err(provenant_confinement::worktrees::WorktreeError::ProjectLayoutUnresolved)
    ));
    provenant_config::bind_project(&roots, location)?;
    let private = String::from_utf8(provenant_os::fixture::run_git(
        &foreign,
        &["rev-parse", "--absolute-git-dir"],
    )?)?;
    let private = PathBuf::from(private.trim());
    let owner = WorktreeOwner {
        attempt_id: None,
        operation_id: None,
        branch: "other-lane".into(),
        base: "1".repeat(40),
        host: provenant_core::HostId::from_bytes([7; 16]),
        created_at: provenant_core::WallTime::from_micros(1)?,
        origin: WorktreeOrigin::Adopted,
        label: None,
        reference: None,
    };
    std::fs::write(
        private.join("provenant-owner.json"),
        serde_json::to_vec(&owner)?,
    )?;
    // An unowned sibling's name is not an extra mandatory source boundary.
    let registry = Registry {
        roots: Some(&roots),
        ..Default::default()
    };
    let (selected, warnings) = protected_worktrees(&registry, &source, &git)?;
    assert!(warnings.is_empty());
    let inventory_for = |source: &Path| {
        provenant_confinement::permissions::MandatoryRoots::for_host(
            &roots,
            &home,
            source,
            &[],
            &[],
            &selected,
        )
    };
    let inventory = inventory_for(&source)?;
    let protected = inventory.protected().to_vec();
    assert!(!foreign_project.join("project-writers").exists());
    assert!(protected.iter().any(|root| root.path == foreign));
    assert!(protected.iter().any(|root| root.path == foreign_common));
    assert!(
        protected
            .iter()
            .any(|root| root.path == foreign_project.join("project-writers")),
        "project allocation root under separate Gitdir owner is protected"
    );
    assert!(
        !protected
            .iter()
            .any(|entry| entry.path == metadata.join("unrelated-writers")),
        "the common directory parent is not a project layout owner"
    );
    assert!(!protected.iter().any(|entry| entry.path == unowned));
    // A human checkout with active/retained writer custody is protected even
    // when it has no lane-provenance marker. Empty retired slots grant none.
    let custody_slot = PathBuf::from(provenant_confinement::worktrees::state_dir_name(&unowned));
    assert!(
        provenant_confinement::worktrees::owned_worktree_paths(
            &foreign_common,
            std::slice::from_ref(&custody_slot)
        )?
        .paths
        .contains(&unowned)
    );
    // An interrupted `git worktree add` leaves an ownerless admin directory
    // without `gitdir`. It names no checkout: the inventory reports it and
    // still protects every resolvable checkout instead of refusing the host.
    // An owned registration without its backlink still refuses (pinned in
    // `malformed_sibling_owner_record_is_protected_not_refused`).
    let interrupted = foreign_common.join("worktrees/interrupted-add");
    std::fs::create_dir(&interrupted)?;
    let reported = |listing: &provenant_confinement::worktrees::OwnedWorktreeListing| {
        listing
            .issues
            .iter()
            .any(|issue| issue.path == interrupted && issue.reason.contains("git worktree prune"))
    };
    let listing =
        provenant_confinement::worktrees::owned_worktree_paths(&foreign_common, &[custody_slot])?;
    assert!(listing.paths.contains(&unowned));
    assert!(reported(&listing));
    // Without custody the registration is still reported.
    assert!(reported(
        &provenant_confinement::worktrees::owned_worktree_paths(&foreign_common, &[])?
    ));
    // A backlink that exists but cannot be parsed may still name a live
    // checkout, so it refuses rather than warns.
    std::fs::write(interrupted.join("gitdir"), b"")?;
    assert!(provenant_confinement::worktrees::owned_worktree_paths(&foreign_common, &[]).is_err());
    std::fs::remove_file(interrupted.join("gitdir"))?;
    std::fs::remove_dir(&interrupted)?;
    assert!(
        !inventory_for(&foreign)?
            .protected()
            .iter()
            .any(|entry| entry.path == foreign)
    );
    let request = confinement_request(
        ProjectId::from_bytes([8; 16]),
        ConfinementRoots {
            host_roots: None,
            cwd: &source,
            home: &home,
            state: &state,
            credential_roots: &provenant_core::CredentialRoots::default(),
            github_roots: &[],
            protected_worktrees: &protected,
            scratch: &root.join("scratch"),
            private_state: &root.join("private"),
            assets: &root.join("assets"),
            prompt_file: None,
        },
        None,
        &run::LaneAccessRequest::default(),
        &Default::default(),
        "command",
        false,
        InventoryContext::Sandboxed,
    )?;
    let mandatory = request
        .permissions
        .policy
        .as_ref()
        .ok_or("policy")?
        .mandatory();
    for path in [
        &foreign,
        &foreign_common,
        &foreign.join("nested"),
        &foreign_common.join("refs"),
        &foreign_project.join("project-writers/future-writer"),
    ] {
        assert!(matches!(
            mandatory.validate_extra_write(&PathGrant {
                path: path.clone(),
                scope: PathScope::Subtree
            }),
            Err(provenant_confinement::permissions::PermissionError::ProtectedOverlap)
        ));
    }
    assert!(
        mandatory
            .validate_extra_write(&PathGrant {
                path: root.join("external-owned-checkout-other"),
                scope: PathScope::Subtree
            })
            .is_ok()
    );
    assert!(
        mandatory
            .validate_extra_write(&PathGrant {
                path: metadata.join("unrelated-writers/future-writer"),
                scope: PathScope::Subtree,
            })
            .is_ok(),
        "unrelated Git metadata parent must not inherit project allocation roots"
    );
    // A checkout pruned after ownership was recorded is still denied by name.
    std::fs::remove_dir_all(&foreign)?;
    assert!(
        inventory_for(&source)?
            .protected()
            .iter()
            .any(|root| root.path == foreign)
    );
    Ok(())
}

// Spec: docs/specs/supervisor.md#plans-refuse-unsafe-roots
// Spec: docs/specs/run-git.md#project-layout-ownership
#[test]
fn launch_inventory_protects_each_registered_project_allocation_root()
-> Result<(), Box<dyn std::error::Error>> {
    // The context-free host inventory no longer guesses layouts from a
    // registered common directory (65c6ad0456). This Git-aware launch input
    // owns the protection instead: every registered project's verified
    // allocation root, including ones not yet created.
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    let state = root.join("state");
    let active_source = root.join("active-source");
    for path in [&home, &state, &active_source] {
        std::fs::create_dir_all(path)?;
    }
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let mut inputs = provenant_core::RootInputs::new(home.clone(), active_source.clone());
    inputs.state_dir = Some(state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let mut allocations = Vec::new();
    for (project, allocation) in [
        ("source", ".claude/worktrees"),
        ("other-project", "project-writers"),
    ] {
        let primary = root.join(project);
        std::fs::create_dir_all(&primary)?;
        provenant_os::fixture::run_git(&primary, &["init", "-q"])?;
        provenant_os::fixture::run_git(&primary, &["commit", "--allow-empty", "-qm", "base"])?;
        let mut ports = provenant_config::PortTable::builtin();
        ports.worktree_layout.roots = vec![PathBuf::from(allocation)];
        ports.worktree_layout.default = PathBuf::from(format!("{allocation}/<branch>"));
        std::fs::create_dir(primary.join(".provenant"))?;
        std::fs::write(
            primary.join(provenant_config::PORTS_CONFIG),
            serde_json::to_vec(&ports)?,
        )?;
        provenant_config::bind_project(
            &roots,
            provenant_config::ProjectLocation::from_verified_primary_checkout(
                primary.join(".git"),
                &primary,
            )?,
        )?;
        allocations.push(primary.join(allocation));
    }
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let registry = Registry {
        roots: Some(&roots),
        ..Default::default()
    };
    let (protected, warnings) = protected_worktrees(&registry, &active_source, &git)?;
    assert!(warnings.is_empty());
    let inventory = provenant_confinement::permissions::MandatoryRoots::for_host(
        &roots,
        &home,
        &active_source,
        &[],
        &[],
        &protected,
    )?;
    for allocation in allocations {
        assert!(
            !allocation.exists(),
            "protection precedes the first checkout"
        );
        assert!(
            protected
                .iter()
                .any(|grant| grant.path == allocation && grant.scope == PathScope::Subtree),
            "{} is not protected",
            allocation.display()
        );
        assert!(matches!(
            inventory.validate_extra_write(&PathGrant {
                path: allocation.join("later-checkout"),
                scope: PathScope::Subtree,
            }),
            Err(provenant_confinement::permissions::PermissionError::ProtectedOverlap)
        ));
    }
    Ok(())
}

#[test]
fn codex_attachment_argv_contains_image_flag() -> Result<(), Box<dyn std::error::Error>> {
    use provenant_providers::Adapter;
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    let cwd = root.join("project");
    let state = root.join("state");
    let scratch = root.join("scratch");
    let private_state = state.join("attempt/provider-state");
    let assets = root.join("release/active");
    for path in [&home, &cwd, &scratch, &assets] {
        std::fs::create_dir_all(path)?;
    }
    provenant_os::fixture::private_state_dir(&state)?;
    std::fs::create_dir_all(&private_state)?;
    let mut inputs = provenant_core::RootInputs::new(home.clone(), cwd.clone());
    inputs.state_dir = Some(state.clone());
    let host_roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let image = root.join("outside/shot.png");
    let access = run::LaneAccessRequest {
        attachments: vec![image.clone()],
        ..Default::default()
    };
    let plan = ConfinedPlan::new(confinement_request(
        ProjectId::parse("0123456789abcdef0123456789abcdef")?,
        ConfinementRoots {
            host_roots: Some(&host_roots),
            cwd: &cwd,
            home: &home,
            state: &state,
            credential_roots: &provenant_core::CredentialRoots::default(),
            github_roots: &[],
            protected_worktrees: &[],
            scratch: &scratch,
            private_state: &private_state,
            assets: &assets,
            prompt_file: None,
        },
        None,
        &access,
        &Default::default(),
        "codex",
        false,
        InventoryContext::Sandboxed,
    )?)?;
    let route = provenant_records::ResolvedRoute {
        selection_context: Default::default(),
        diagnostics: Default::default(),
        user_skills: true,
        access: Default::default(),
        extra: Default::default(),
        adapter: "codex".into(),
        model: "fixture".into(),
        effort: None,
        catalogue_revision: "fixture".into(),
        account_key: None,
        host: "local".into(),
        alternatives: Default::default(),
        exclusions: Vec::new(),
        eligibility: provenant_records::RouteEligibility::Eligible,
        readiness: provenant_records::RouteReadiness::Ready {
            availability_warning: None,
            extra: Default::default(),
            availability_ref: "fixture".into(),
            expires_unix_seconds: 100,
        },
        confidentiality: provenant_records::RouteConfidentiality {
            extra: Default::default(),
            evidence_ref: "fixture".into(),
        },
        pool_selection: None,
    };
    let prompt = Prompt::new("describe".into());
    let launch_policy = provenant_records::policy::Policy::default();
    let launch = provenant_providers::codex::Codex.prepare(PrepareInput {
        credential_roots: plan.permissions().credential_roots.clone(),
        images: &access.attachments,
        policy: &launch_policy,
        command: None,
        route: &route,
        provider_model: None,
        confined: &plan,
        prompt: &prompt,
        continuation: None,
        grant_digest: "fixture",
        executable: Path::new("/opt/homebrew/Cellar/codex/fixture/bin/codex"),
        home: &home,
        user: "fixture".as_ref(),
        host_var: &|_| None,
        skill_stage_max_bytes: 0,
        account: None,
        token: None,
        cwd: &cwd,
        git_context: false,
        nonce: [0; 16],
        provenant: LaneRuntime {
            executable: Path::new("/fixture/provenant/bin/provenant"),
            git: Path::new("/usr/bin/git"),
            state: &state,
            project: &cwd,
            home: &home,
            depth: 1,
            attempt: provenant_core::AttemptId::from_bytes([7; 16]),
            assets: &assets,
        },
    })?;
    let image_argument = image.to_str().ok_or("image path")?;
    assert!(
        launch
            .argv
            .windows(2)
            .any(|pair| pair == ["--image", image_argument])
    );
    Ok(())
}

#[test]
fn attachment_read_grant_is_exact() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    let cwd = root.join("project");
    let state = root.join("state");
    let scratch = root.join("scratch");
    let private_state = state.join("attempt/provider-state");
    let assets = root.join("release/active");
    for path in [&home, &cwd, &scratch, &assets] {
        std::fs::create_dir_all(path)?;
    }
    provenant_os::fixture::private_state_dir(&state)?;
    std::fs::create_dir_all(&private_state)?;
    let mut inputs = provenant_core::RootInputs::new(home.clone(), cwd.clone());
    inputs.state_dir = Some(state.clone());
    let host_roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let image = root.join("outside/image.png");
    let access = run::LaneAccessRequest {
        attachments: vec![image.clone()],
        ..Default::default()
    };
    let request = confinement_request(
        ProjectId::parse("0123456789abcdef0123456789abcdef")?,
        ConfinementRoots {
            host_roots: Some(&host_roots),
            cwd: &cwd,
            home: &home,
            state: &state,
            credential_roots: &provenant_core::CredentialRoots::default(),
            github_roots: &[],
            protected_worktrees: &[],
            scratch: &scratch,
            private_state: &private_state,
            assets: &assets,
            prompt_file: None,
        },
        None,
        &access,
        &Default::default(),
        "cursor",
        false,
        InventoryContext::Sandboxed,
    )?;
    assert!(request.permissions.read_roots.contains(&PathGrant {
        path: image.clone(),
        scope: PathScope::Exact
    }));
    assert!(
        !request
            .permissions
            .read_roots
            .iter()
            .any(|grant| grant.path == image.parent().expect("image parent"))
    );
    Ok(())
}

#[test]
fn lane_plan_reads_the_active_release_root() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp.path())?;
    let home = root.join("home");
    let cwd = root.join("project");
    let state = root.join("state");
    let scratch = root.join("scratch");
    let private_state = state.join("attempt/provider-state");
    let assets = root.join("release/active");
    for path in [&home, &cwd, &scratch, &assets] {
        std::fs::create_dir_all(path)?;
    }
    provenant_os::fixture::private_state_dir(&state)?;
    std::fs::create_dir_all(&private_state)?;
    let mut inputs = provenant_core::RootInputs::new(home.clone(), cwd.clone());
    inputs.state_dir = Some(state.clone());
    let host_roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let prompt = state.join("attempt/prompt.md");
    for entry in REGISTRY {
        let request = confinement_request(
            ProjectId::parse("0123456789abcdef0123456789abcdef")?,
            ConfinementRoots {
                host_roots: Some(&host_roots),
                cwd: &cwd,
                home: &home,
                state: &state,
                credential_roots: &provenant_core::CredentialRoots::default(),
                github_roots: &[],
                protected_worktrees: &[],
                scratch: &scratch,
                private_state: &private_state,
                assets: &assets,
                prompt_file: Some(&prompt),
            },
            None,
            &run::LaneAccessRequest::default(),
            &Default::default(),
            entry.adapter.id(),
            true,
            InventoryContext::Sandboxed,
        )?;
        assert!(request.permissions.read_roots.contains(&PathGrant {
            path: assets.clone(),
            scope: PathScope::Subtree,
        }));
        let plan = ConfinedPlan::new(request)?;
        assert!(plan.permissions().read_roots.contains(&PathGrant {
            path: prompt.to_owned(),
            scope: PathScope::Exact,
        }));
        assert!(
            !plan
                .permissions()
                .read_roots
                .iter()
                .any(|grant| { grant.path == prompt.parent().expect("attempt") })
        );
    }
    Ok(())
}

#[test]
fn writers_read_the_primary_checkouts_untracked_scratch() -> Result<(), Box<dyn std::error::Error>>
{
    let project = tempfile::tempdir()?;
    let canonical = std::fs::canonicalize(project.path())?;
    let root = canonical.as_path();
    assert!(project_scratch_reads(root).is_empty());
    let scratch = root.join(provenant_config::repository_files::SCRATCH);
    std::fs::create_dir_all(&scratch)?;
    // A directory the repository merely names grants nothing: declaring one
    // is the `read_paths` setting's job, not a compiled-in name.
    std::fs::create_dir(root.join("shared"))?;
    std::fs::create_dir(root.join(".provenant/other"))?;
    let paths = |grants: Vec<PathGrant>| -> Vec<PathBuf> {
        assert!(grants.iter().all(|grant| grant.scope == PathScope::Subtree));
        grants.into_iter().map(|grant| grant.path).collect()
    };
    assert_eq!(paths(project_scratch_reads(root)), vec![scratch.clone()]);
    // A link could point the grant anywhere.
    std::fs::remove_dir(&scratch)?;
    std::os::unix::fs::symlink("/", &scratch)?;
    assert!(project_scratch_reads(root).is_empty());
    Ok(())
}

#[test]
fn project_scratch_reads_rejects_a_symlinked_parent_outside_the_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    std::fs::create_dir(outside.path().join("scratch"))?;
    std::os::unix::fs::symlink(outside.path(), project.path().join(".provenant"))?;
    assert!(project_scratch_reads(project.path()).is_empty());
    // An in-checkout parent link is safe, and grants its canonical target.
    std::fs::remove_file(project.path().join(".provenant"))?;
    std::fs::create_dir_all(project.path().join("owned/scratch"))?;
    std::os::unix::fs::symlink("owned", project.path().join(".provenant"))?;
    let canonical = std::fs::canonicalize(project.path())?;
    assert_eq!(
        project_scratch_reads(project.path()),
        vec![PathGrant {
            path: canonical.join("owned/scratch"),
            scope: PathScope::Subtree,
        }]
    );
    Ok(())
}

#[test]
fn host_write_paths_reach_writers_only() {
    let host = provenant_confinement::run_config::RunConfig {
        writer_writes: vec!["/p/shared/locks".into()],
        ..Default::default()
    };
    let access = run::LaneAccessRequest {
        write_roots: vec!["/p/extra".into()],
        ..Default::default()
    };
    let paths = |writer| -> Vec<PathBuf> {
        write_roots(&access, &host, writer, "project")
            .into_iter()
            .map(|grant| grant.path)
            .collect()
    };
    assert_eq!(
        paths(true),
        [PathBuf::from("/p/extra"), "/p/shared/locks".into()]
    );
    assert_eq!(paths(false), [PathBuf::from("/p/extra")]);
}

#[test]
fn writer_plan_roots_are_resolved_for_the_selected_project() {
    use provenant_confinement::run_config::{ProjectRunConfig, RunConfig};
    let config = RunConfig {
        writer_writes: vec!["/host/locks".into()],
        projects: [
            (
                "a".into(),
                ProjectRunConfig {
                    writer_writes: Some(vec!["/a/locks".into()]),
                    ..Default::default()
                },
            ),
            (
                "b".into(),
                ProjectRunConfig {
                    writer_writes: Some(vec!["/b/locks".into()]),
                    ..Default::default()
                },
            ),
        ]
        .into(),
        ..Default::default()
    };
    let roots = write_roots(&run::LaneAccessRequest::default(), &config, true, "a");
    assert_eq!(
        roots,
        vec![PathGrant {
            path: "/a/locks".into(),
            scope: PathScope::Subtree
        }]
    );
    assert!(
        !roots
            .iter()
            .any(|grant| grant.path == Path::new("/b/locks"))
    );
}

#[test]
fn setup_stays_below_run_owned_roots_without_following_links()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("provenant-setup-{}", std::process::id()));
    std::fs::create_dir(&base)?;
    let base = canonical(&base)?;
    let (scratch, state, outside) = (base.join("tmp"), base.join("state"), base.join("out"));
    for path in [&scratch, &state, &outside] {
        std::fs::create_dir(path)?;
    }
    let roots = [scratch.as_path(), state.as_path()];
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        apply_setup(
            &[
                SetupStep::CreateDir(scratch.join("private-config/nested")),
                SetupStep::CreateDir(scratch.join("private-config/nested")),
                SetupStep::Symlink {
                    link: scratch.join("private-config/packages"),
                    target: outside.clone(),
                },
            ],
            &roots,
            None,
        )?;
        assert!(scratch.join("private-config/nested").is_dir());
        apply_setup(
            &[SetupStep::CreateDir(outside.join("projects/session"))],
            &roots,
            Some(&outside),
        )?;
        assert!(outside.join("projects/session").is_dir());
        assert!(
            apply_setup(
                &[SetupStep::CreateDir(outside.join("credentials/new"))],
                &roots,
                Some(&outside)
            )
            .is_err()
        );
        assert!(
            apply_setup(
                &[SetupStep::Symlink {
                    link: outside.join("projects/link"),
                    target: state.clone()
                }],
                &roots,
                Some(&outside)
            )
            .is_err()
        );
        std::os::unix::fs::symlink(&outside, scratch.join("escape"))?;
        for step in [
            SetupStep::CreateDir(outside.join("x")),
            SetupStep::CreateDir(scratch.join("../out/x")),
            SetupStep::CreateDir(scratch.join("escape/x")),
            SetupStep::Symlink {
                link: scratch.join("private-config/packages/x"),
                target: outside.clone(),
            },
        ] {
            assert!(apply_setup(&[step], &roots, None).is_err());
        }
        // A run-owned root exists already, so creating it again is a no-op.
        apply_setup(&[SetupStep::CreateDir(scratch.clone())], &roots, None)?;
        assert!(!outside.join("x").exists());
        Ok(())
    })();
    std::fs::remove_dir_all(&base)?;
    result
}

#[test]
fn provider_setup_recovers_after_interrupted_preparation_idempotently()
-> Result<(), Box<dyn std::error::Error>> {
    let base =
        std::env::temp_dir().join(format!("provenant-setup-recovery-{}", std::process::id()));
    std::fs::create_dir(&base)?;
    let base = canonical(&base)?;
    let (scratch, state) = (base.join("tmp"), base.join("state"));
    for path in [&scratch, &state] {
        std::fs::create_dir(path)?;
    }
    let roots = [scratch.as_path(), state.as_path()];
    let file = scratch.join("settings.json");
    let setup = |contents: &[u8]| {
        apply_setup(
            &[SetupStep::WriteFile {
                path: file.clone(),
                bytes: contents.to_vec(),
            }],
            &roots,
            None,
        )
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        setup(b"first")?;
        // A crash after setup but before the launch claim leaves these
        // entries in place for the next preparation of the same attempt.
        setup(b"first")?;
        assert_eq!(std::fs::read(&file)?, b"first");

        setup(b"second")?;
        assert_eq!(std::fs::read(&file)?, b"second");
        Ok(())
    })();
    std::fs::remove_dir_all(&base)?;
    result
}

#[test]
fn a_task_may_read_only_its_own_nodes_graph_inputs() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let state = super::canonical(temp.path())?;
    let project = "p1";
    let context = |graph: &str, node: &str| provenant_records::run::WorkContext {
        graph_id: Some(graph.into()),
        node_id: Some(node.into()),
        ..Default::default()
    };
    let inputs = |graph: &str, node: &str| {
        super::graph_node_inputs_directory(&state, project, graph, node).expect("path-safe")
    };
    for (graph, node) in [("g", "mine"), ("g", "sibling"), ("other", "mine")] {
        std::fs::create_dir_all(inputs(graph, node))?;
    }
    let check = |context: Option<&provenant_records::run::WorkContext>, root: &Path| {
        super::check_graph_inputs_root(&state, project, context, Some(root))
    };
    let mine = context("g", "mine");
    // No grant requested, and its own directory, are accepted.
    assert!(super::check_graph_inputs_root(&state, project, None, None).is_ok());
    assert!(check(Some(&mine), &inputs("g", "mine")).is_ok());
    // The shared root, every ancestor, other nodes and other graphs are not.
    let shared = super::graph_inputs_directory(&state);
    for refused in [
        shared.clone(),
        shared.join(project),
        shared.join(project).join("g"),
        inputs("g", "sibling"),
        inputs("other", "mine"),
        inputs("g", "mine").join("nested"),
        inputs("g", "mine").join(".."),
        state.clone(),
    ] {
        assert!(
            check(Some(&mine), &refused).is_err(),
            "{} must be refused",
            refused.display()
        );
    }
    // A task naming no graph node has no directory to be granted.
    assert!(check(None, &inputs("g", "mine")).is_err());
    // Names a case-insensitive filesystem would merge, and names that are not
    // path-safe, still get separate directories, and one is refused the other.
    assert_ne!(inputs("g", "Review"), inputs("g", "review"));
    assert_ne!(inputs("G", "review"), inputs("g", "review"));
    assert_ne!(inputs("g", ".."), inputs("g", "."));
    for (graph, node) in [("g", "Review"), ("g", "review"), ("g", "..")] {
        std::fs::create_dir_all(inputs(graph, node))?;
    }
    let upper = context("g", "Review");
    let lower = context("g", "review");
    assert!(check(Some(&upper), &inputs("g", "Review")).is_ok());
    assert!(check(Some(&lower), &inputs("g", "review")).is_ok());
    assert!(check(Some(&upper), &inputs("g", "review")).is_err());
    assert!(check(Some(&lower), &inputs("g", "Review")).is_err());
    assert!(check(Some(&context("g", "..")), &shared.join(project).join("g")).is_err());
    // A link standing in for the node's directory is not followed.
    std::fs::remove_dir(inputs("g", "mine"))?;
    std::os::unix::fs::symlink(inputs("g", "sibling"), inputs("g", "mine"))?;
    assert!(check(Some(&mine), &inputs("g", "mine")).is_err());
    Ok(())
}

#[test]
fn prelaunch_login_failures_keep_auth_when_availability_is_absent()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_providers::{ProviderError, accounts::Registration};
    assert!(!violates_account_pin(None, None, Some("other"), "codex"));
    assert!(!violates_account_pin(
        Some("key"),
        Some("codex"),
        Some("key"),
        "codex"
    ));
    assert!(violates_account_pin(
        Some("key"),
        Some("codex"),
        Some("other"),
        "codex"
    ));
    assert!(violates_account_pin(
        Some("key"),
        Some("codex"),
        Some("key"),
        "claude"
    ));
    let entries: Vec<Registration> = ["work", "personal"].into_iter().map(|label| {
        serde_json::from_value(serde_json::json!({"adapter": "codex", "label": label, "key": label, "directory": format!("/fixture/{label}")}))
    }).collect::<Result<_, _>>()?;
    let route: ResolvedRoute = serde_json::from_value(serde_json::json!({
            "selection_context":{"workload":"general","writes":false},
            "diagnostics":serde_json::to_value(provenant_records::route_selection::RouteDiagnostics::default()).unwrap(),
        "adapter": "codex", "model": "example", "catalogue_revision": "fixture",
        "host": "fixture", "alternatives": [], "exclusions": [],
        "confidentiality": {"evidence_ref": "fixture"}, "eligibility": "eligible",
        "readiness": {"status": "unavailable", "reason": "unknown_availability"}
    }))?;
    let mut failures = std::collections::BTreeMap::new();
    for (entry, error) in entries.iter().zip([
        ProviderError::LoginRequired,
        ProviderError::CredentialNotFound,
    ]) {
        let AccountObservationError::AuthRequired(detail) =
            account_observation_error(entry, &error)
        else {
            panic!("login failure lost its type")
        };
        assert!(detail.contains("codex login"));
        assert!(detail.contains(&format!("CODEX_HOME='/fixture/{}'", entry.label)));
        failures.insert((entry.adapter.clone(), entry.key.clone()), detail);
    }
    assert!(unavailable_auth_detail(&route, None, &entries, &failures).is_some());
    failures.remove(&("codex".into(), "personal".into()));
    assert!(unavailable_auth_detail(&route, None, &entries, &failures).is_none());
    assert!(unavailable_auth_detail(&route, Some("work"), &entries, &failures).is_some());
    assert!(matches!(
        account_observation_error(&entries[0], &ProviderError::IdentityMismatch),
        AccountObservationError::Other(_)
    ));
    assert!(matches!(
        account_observation_error(&entries[0], &ProviderError::RefreshDeferred),
        AccountObservationError::Other(_)
    ));
    assert!(matches!(
        account_observation_error(&entries[0], &ProviderError::CredentialUnavailable),
        AccountObservationError::AuthRequired(_)
    ));
    assert!(matches!(
        account_observation_error(&entries[0], &ProviderError::UnknownIdentity),
        AccountObservationError::Other(_)
    ));
    assert!(matches!(
        account_observation_error(
            &entries[0],
            &ProviderError::ProbeDirectory("fixture".into())
        ),
        AccountObservationError::Other(_)
    ));
    Ok(())
}

#[test]
fn absent_default_login_differs_from_directory_integrity_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let mut spec = *AdapterSpec::get("codex").unwrap();
    spec.identity.name = "fixture";
    spec.login.hint = "fixture login";
    let missing = temp.path().join("missing");
    assert!(
        default_directory_error(&spec, &missing, "not found".into(), None)
            .to_string()
            .contains("fixture")
    );
    assert_eq!(
        default_directory_error(&spec, &missing, "not found".into(), None).skip_kind(),
        SkipKind::AuthRequired
    );
    let configured =
        default_directory_error(&spec, &missing, "not found".into(), Some("CODEX_HOME"));
    let configured_message = configured.to_string();
    assert_eq!(configured.skip_kind(), SkipKind::Account);
    assert!(configured_message.contains("CODEX_HOME"));
    assert!(!configured_message.contains(&missing.display().to_string()));
    assert!(configured_message.contains("check or unset CODEX_HOME"));
    assert!(!configured_message.contains("login is missing"));
    assert_eq!(
        default_directory_error(&spec, temp.path(), "permission denied".into(), None).skip_kind(),
        SkipKind::Account
    );
    #[cfg(unix)]
    {
        let broken = temp.path().join("broken-link");
        std::os::unix::fs::symlink(&missing, &broken)?;
        assert_eq!(
            default_directory_error(&spec, &broken, "broken link".into(), None).skip_kind(),
            SkipKind::Account
        );
    }
    assert_eq!(
        AccountObservationError::VersionUnavailable("codex executable missing".into()).skip_kind(),
        SkipKind::Unavailable
    );
    Ok(())
}

#[test]
fn staged_skill_files_are_written_outside_writable_scratch()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let temporary = temp.path().join("tmp");
    std::fs::create_dir_all(&temporary)?;
    let scratch = temporary.join("candidate-0");
    let stage = temporary.join("candidate-0-skills");
    apply_setup_directory(&[&temporary], &scratch)?;
    apply_setup_directory(&[&temporary], &stage)?;
    apply_setup(
        &[
            SetupStep::CreateDir(stage.join("example")),
            SetupStep::WriteFile {
                path: stage.join("example/SKILL.md"),
                bytes: b"staged".to_vec(),
            },
        ],
        &[&stage],
        None,
    )?;
    assert_eq!(std::fs::read(stage.join("example/SKILL.md"))?, b"staged");
    assert!(!stage.starts_with(&scratch));
    assert!(!scratch.starts_with(&stage));
    Ok(())
}

#[test]
fn live_child_source_uses_its_selected_directory_and_rechecks_authority()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_core::{AttemptId, WallTime};
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let home = base.join("home");
    let state = base.join("state");
    let project = base.join("parent");
    let scratch = base.join("scratch");
    for path in [&home, &state, &project, &scratch] {
        std::fs::create_dir(path)?;
    }
    let mut root_input = provenant_core::RootInputs::new(home.clone(), project.clone());
    root_input.state_dir = Some(state.clone());
    let roots = root_input.resolve(&provenant_os::fs::SystemPathResolver)?;
    let registry = Registry {
        roots: Some(&roots),
        home: Some(&home),
        assets: None,
        cwd: Some(&project),
        state_root: Some(&state),
        project_id: None,
        host: None,
        cancel: None,
        repo_facts: Default::default(),
    };
    let mut task = super::super::tests::trace_run(
        50,
        AttemptId::from_bytes([51; 16]),
        WallTime::from_micros(100)?,
    )?
    .request
    .task;
    task.writer = None;
    task.head = None;
    task.access.source_root = Some(scratch.clone());
    task.access.source_identity = Some(source_identity(&scratch)?);
    task.access.source_live = true;
    assert_eq!(source_cwd(&registry, &task)?, scratch);
    let mut changed_identity = task.clone();
    changed_identity
        .access
        .source_identity
        .as_mut()
        .ok_or("identity")?
        .inode ^= 1;
    assert!(source_cwd(&registry, &changed_identity).is_err());
    for root in [&state, &home.join(".codex")] {
        std::fs::create_dir_all(root)?;
        let mut denied = task.clone();
        denied.access.source_root = Some(root.clone());
        denied.access.source_identity = Some(source_identity(root)?);
        // A state root is still refused at the source boundary. A credential
        // root is now an access-aware preparation warning under host access,
        // not a pre-route source_cwd refusal.
        if root == &state {
            assert!(source_cwd(&registry, &denied).is_err());
        } else {
            assert_eq!(source_cwd(&registry, &denied)?, *root);
        }
    }
    Ok(())
}

#[test]
fn source_cwd_matches_declared_admission_for_registered_worktree_locations()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_core::{AttemptId, WallTime};
    use provenant_os::exec::{ExecOptions, Executor, Termination};
    use std::time::Duration;

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let home = base.join("home");
    let state = base.join("state");
    let project = base.join("repo");
    let git_home = base.join("git-home");
    for directory in [&home, &project, &git_home] {
        std::fs::create_dir(directory)?;
    }
    provenant_os::fixture::private_state_dir(&state)?;
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let git = init_fixture_repository(&executor, &project, &git_home)?;
    std::fs::write(project.join("subject"), "registered source")?;
    for args in [vec!["add", "subject"], vec!["commit", "-qm", "subject"]] {
        let argv: Vec<std::ffi::OsString> = std::iter::once(git.clone().into_os_string())
            .chain(args.into_iter().map(Into::into))
            .collect();
        let env = provenant_os::fixture::git_env();
        let mut options = ExecOptions::new(&argv, &project, Duration::from_secs(5));
        options.env = Some(&env);
        assert_eq!(executor.execute(options)?.termination, Termination::Exit(0));
    }
    let head = run::resolve_git_base(&git, &project, "HEAD")?;
    let mut input = provenant_core::RootInputs::new(home.clone(), project.clone());
    input.state_dir = Some(state.clone());
    let roots = input.resolve(&provenant_os::fs::SystemPathResolver)?;
    let registry = Registry {
        roots: Some(&roots),
        home: Some(&home),
        cwd: Some(&project),
        state_root: Some(&state),
        ..Default::default()
    };
    let mut task = super::super::tests::trace_run(
        50,
        AttemptId::from_bytes([81; 16]),
        WallTime::from_micros(200)?,
    )?
    .request
    .task;
    task.writer = None;
    task.head = Some(head.clone());
    task.base = Some(head.clone());
    task.access.source_live = false;

    for source in [
        project.join(".worktrees/x"),
        project.join(".claude/worktrees/x"),
        base.join("outside-worktree"),
    ] {
        std::fs::create_dir_all(source.parent().ok_or("worktree parent")?)?;
        let argv: Vec<std::ffi::OsString> = [
            git.clone().into_os_string(),
            "worktree".into(),
            "add".into(),
            "--detach".into(),
            "-q".into(),
            source.clone().into_os_string(),
            head.clone().into(),
        ]
        .into();
        let env = provenant_os::fixture::git_env();
        let mut options = ExecOptions::new(&argv, &project, Duration::from_secs(5));
        options.env = Some(&env);
        assert_eq!(executor.execute(options)?.termination, Termination::Exit(0));

        task.access.source_root = Some(source.clone());
        task.access.source_identity = Some(source_identity(&source)?);
        let admission = crate::run::admit_source_root(
            &project,
            &state,
            &source,
            crate::run::SourceAdmissionMode::Registered,
        )?;
        assert_eq!(admission.path, source);
        let prepared = source_cwd(&registry, &task)
            .unwrap_or_else(|error| panic!("source {}: {error}", source.display()));
        assert_eq!(prepared, admission.path);
        assert!(
            !admission
                .warnings
                .iter()
                .any(|warning| { warning.source.contains("credential root") })
        );
        if source.ends_with(".claude/worktrees/x") {
            assert!(admission.warnings.iter().any(|warning| {
                warning.path == project.join(".claude")
                    && warning.source == "project-local agent configuration (.claude)"
            }));
        }
    }

    let protected = home.join(".ssh");
    std::fs::create_dir_all(protected.parent().ok_or("credential parent")?)?;
    let argv: Vec<std::ffi::OsString> = [
        git.clone().into_os_string(),
        "worktree".into(),
        "add".into(),
        "--detach".into(),
        "-q".into(),
        protected.clone().into_os_string(),
        head.clone().into(),
    ]
    .into();
    let env = provenant_os::fixture::git_env();
    let mut options = ExecOptions::new(&argv, &project, Duration::from_secs(5));
    options.env = Some(&env);
    assert_eq!(executor.execute(options)?.termination, Termination::Exit(0));
    task.access.source_root = Some(protected.clone());
    task.access.source_identity = Some(source_identity(&protected)?);
    let admission = crate::run::admit_source_root(
        &project,
        &state,
        &protected,
        crate::run::SourceAdmissionMode::Registered,
    )?;
    assert_eq!(admission.path, protected);
    assert!(source_cwd(&registry, &task).is_ok());
    Ok(())
}

#[test]
fn graph_read_only_snapshot_survives_moving_and_replaced_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_core::{AttemptId, OperationId, WallTime};
    use provenant_os::exec::{ExecOptions, Executor, Termination};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let home = base.join("home");
    let state = base.join("state");
    let project = base.join("repo");
    let assets = base.join("assets");
    let git_home = base.join("git-home");
    for path in [&home, &state, &project, &assets, &git_home] {
        std::fs::create_dir(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let git = init_fixture_repository(&executor, &project, &git_home)?;
    std::fs::write(project.join("subject"), "verified checkout")?;
    for args in [vec!["add", "subject"], vec!["commit", "-qm", "subject"]] {
        let argv: Vec<std::ffi::OsString> = std::iter::once(git.clone().into_os_string())
            .chain(args.into_iter().map(Into::into))
            .collect();
        let env = provenant_os::fixture::git_env();
        let mut options = ExecOptions::new(&argv, &project, Duration::from_secs(5));
        options.env = Some(&env);
        let result = executor.execute(options)?;
        assert_eq!(result.termination, Termination::Exit(0));
    }
    let head = run::resolve_git_base(&git, &project, "HEAD")?;
    let source = base.join("source");
    let added_args = vec![
        git.clone().into_os_string(),
        "worktree".into(),
        "add".into(),
        "--detach".into(),
        "-q".into(),
        source.clone().into_os_string(),
        head.clone().into(),
    ];
    let added = executor.execute(ExecOptions::new(
        &added_args,
        &project,
        Duration::from_secs(5),
    ))?;
    assert_eq!(added.termination, Termination::Exit(0));
    std::fs::write(project.join("subject"), "wrong checkout")?;
    std::fs::write(source.join("subject"), "uncommitted source edit")?;
    let fake = assets.join("fake-provider");
    std::fs::write(
        &fake,
        "#!/bin/sh\ncat subject; : > \"$SOURCE_READY\"; while [ ! -f \"$SOURCE_GO\" ]; do sleep 0.05; done; cat subject\n",
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(
        state.join("config.toml"),
        format!(
            "schema_version = 1\n[domains.fabric.commands.fake]\nargv = ['{}']\nruntimes = ['/bin/sh']\n",
            fake.display()
        ),
    )?;
    let roots = provenant_core::RootInputs {
        state_dir: Some(state.clone()),
        ..provenant_core::RootInputs::new(home.clone(), project.clone())
    }
    .resolve(&provenant_os::fs::SystemPathResolver)?;
    let utility =
        provenant_confinement::UtilityRuntime::new(&git, &git_home, roots.state.as_path())?;
    let budget = provenant_confinement::UtilityBudget::bounded(std::time::Duration::from_secs(5))?;
    let cancel = provenant_core::CancelToken::new();
    let repo = utility.open_repo(&executor, &project, budget, &cancel)?;
    let binding = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::new(repo.common_git_dir())?,
    )?;
    let registry = Registry {
        roots: Some(&roots),
        home: Some(&home),
        assets: Some(&assets),
        cwd: Some(&project),
        state_root: Some(&state),
        project_id: Some(binding.project_id()),
        host: None,
        cancel: Some(&cancel),
        repo_facts: Default::default(),
    };
    let mut task = super::super::tests::trace_run(
        50,
        AttemptId::from_bytes([51; 16]),
        WallTime::from_micros(100)?,
    )?
    .request
    .task;
    task.head = Some(head.clone());
    task.base = Some(head.clone());
    task.access.source_root = Some(source.clone());
    task.access.source_identity = Some(source_identity(&source)?);
    task.route = run::RequestedRoute::Adapter {
        required_family: None,
        extra: Default::default(),
        provider: "command".into(),
        name: "fake".into(),
    };
    let paths = run::LaunchPaths {
        attempt_id: AttemptId::from_bytes([52; 16]),
        operation_id: OperationId::parse("source-test")?,
        task_index: 0,
        lane_depth: 1,
        deadline_unix_ms: u64::MAX,
        scratch: base.join("scratch"),
        provider_state: base.join("provider-state"),
        temporary: base.join("tmp"),
        temporary_alias: None,
    };
    for path in [&paths.scratch, &paths.provider_state, &paths.temporary] {
        std::fs::create_dir(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    // A separate Git directory's parent is not the checkout and must never
    // become an implicit source grant.
    let separate = base.join("separate-checkout");
    std::fs::create_dir(&separate)?;
    let separate_git = base.join(".git");
    let init_args = vec![
        git.clone().into_os_string(),
        "init".into(),
        "-q".into(),
        "--separate-git-dir".into(),
        separate_git.clone().into_os_string(),
        separate.clone().into_os_string(),
    ];
    let init = executor.execute(ExecOptions::new(&init_args, &base, Duration::from_secs(5)))?;
    assert_eq!(init.termination, Termination::Exit(0));
    let separate_repo = utility.open_repo(&executor, &separate, budget, &cancel)?;
    assert_eq!(separate_repo.common_git_dir(), separate_git);
    assert_eq!(
        run::resolve_reader_source(&state, &separate, &separate)?,
        separate
    );
    assert!(run::resolve_reader_source(&state, &separate, &base).is_err());
    let subdir = project.join("nested");
    std::fs::create_dir(&subdir)?;
    assert_eq!(
        run::resolve_reader_source(&state, &subdir, &subdir)?,
        project
    );
    let mut primary = task.clone();
    primary.access.source_root = Some(project.clone());
    primary.access.source_identity = Some(source_identity(&project)?);
    assert_eq!(source_cwd(&registry, &primary)?, project);
    let mut missing_identity = task.clone();
    missing_identity.access.source_identity = None;
    assert!(
        source_cwd(&registry, &missing_identity)
            .unwrap_err()
            .to_string()
            .contains("identity changed")
    );
    let mut replaced = task.clone();
    replaced
        .access
        .source_identity
        .as_mut()
        .ok_or("source identity")?
        .inode ^= 1;
    assert!(
        source_cwd(&registry, &replaced)
            .unwrap_err()
            .to_string()
            .contains("identity changed")
    );
    let mut protected = task.clone();
    protected.access.source_root = Some(state.clone());
    assert!(
        source_cwd(&registry, &protected)
            .unwrap_err()
            .to_string()
            .contains("not an allowed read root")
    );
    let foreign = base.join("foreign");
    std::fs::create_dir(&foreign)?;
    init_fixture_repository(&executor, &foreign, &git_home)?;
    protected.access.source_root = Some(foreign.clone());
    let error = source_cwd(&registry, &protected).unwrap_err().to_string();
    assert!(error.contains("no longer registered"));
    assert!(!error.contains(&foreign.to_string_lossy().into_owned()));
    // A live child uses the selected scratch checkout, even when it was not
    // registered and belongs to another project. Immutable snapshots above
    // retain their stricter source binding.
    let mut live = task.clone();
    live.head = None;
    live.base = None;
    live.access.source_root = Some(foreign.clone());
    live.access.source_identity = Some(source_identity(&foreign)?);
    live.access.source_live = true;
    assert_eq!(source_cwd(&registry, &live)?, foreign);
    let prepared_live = prepare_command(
        &registry,
        &live,
        &paths,
        None,
        Some(&|_| Ok(fake.clone())),
        "command",
        "fake",
    )?;
    assert_eq!(prepared_live.cwd, foreign);
    assert!(
        prepared_live
            .confinement
            .as_ref()
            .ok_or("live confinement")?
            .plan
            .permissions()
            .protected_roots
            .iter()
            .any(|root| root.path == foreign)
    );
    let launch = prepare_command(
        &registry,
        &task,
        &paths,
        None,
        Some(&|_| Ok(fake.clone())),
        "command",
        "fake",
    )?;
    assert!(launch.cwd.starts_with(&paths.temporary));
    assert_ne!(launch.cwd, source);
    let plan = &launch
        .confinement
        .as_ref()
        .ok_or("missing confinement")?
        .plan;
    assert!(
        plan.permissions()
            .read_roots
            .iter()
            .any(|grant| grant.path == launch.cwd)
    );
    assert!(
        !plan
            .permissions()
            .read_roots
            .iter()
            .any(|grant| grant.path == source)
    );
    assert!(
        !plan
            .permissions()
            .read_roots
            .iter()
            .any(|grant| grant.path == project)
    );
    let git_reads: Vec<_> = plan
        .permissions()
        .read_only
        .as_ref()
        .ok_or("Git authority")?
        .git_read_paths()
        .collect();
    assert_eq!(
        git_reads,
        vec![repo.common_git_dir().join("objects").as_path()]
    );
    let live_source = source.clone();
    let ready = base.join("provider-ready");
    let proceed = base.join("provider-proceed");
    let thread_ready = ready.clone();
    let thread_proceed = proceed.clone();
    let thread_git = git.clone();
    let thread_home = git_home.clone();
    let move_while_running = std::thread::spawn(move || -> std::io::Result<()> {
        use provenant_core::Clock;
        let clock = provenant_os::clock::SystemClock::new();
        let deadline =
            provenant_core::WaitBudget::cli(clock.mono_now(), 5).map_err(std::io::Error::other)?;
        let (_sender, wait) = std::sync::mpsc::channel::<()>();
        while !thread_ready.exists() {
            if deadline.remaining(clock.mono_now()).as_micros() == 0 {
                return Err(std::io::Error::other("provider did not start"));
            }
            let _ = wait.recv_timeout(Duration::from_millis(10));
        }
        std::fs::write(live_source.join("subject"), "changed while provider ran")?;
        let args: Vec<std::ffi::OsString> = [
            thread_git.as_os_str(),
            "-c".as_ref(),
            "core.hooksPath=/dev/null".as_ref(),
            "commit".as_ref(),
            "--allow-empty".as_ref(),
            "-qm".as_ref(),
            "concurrent move".as_ref(),
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let mut env = vec![
            ("HOME".into(), thread_home.into_os_string()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ];
        env.extend(provenant_os::fixture::fixture_git_settings());
        let mut options = ExecOptions::new(&args, &live_source, Duration::from_secs(5));
        options.env = Some(&env);
        let result = provenant_os::exec::SystemExecutor::new(1)
            .map_err(std::io::Error::other)?
            .execute(options)
            .map_err(std::io::Error::other)?;
        if result.termination != Termination::Exit(0) {
            return Err(std::io::Error::other("source checkout did not advance"));
        }
        std::fs::write(thread_proceed, "continue")
    });
    let env = vec![
        ("SOURCE_READY".into(), ready.into_os_string()),
        ("SOURCE_GO".into(), proceed.into_os_string()),
        ("PATH".into(), "/usr/bin:/bin".into()),
    ];
    let mut options = ExecOptions::new(&launch.argv, &launch.cwd, Duration::from_secs(10));
    options.env = Some(&env);
    let output = executor.execute(options)?;
    move_while_running
        .join()
        .map_err(|_| "source mutation thread panicked")??;
    assert_eq!(output.termination, Termination::Exit(0));
    assert_eq!(output.stdout.bytes, b"verified checkoutverified checkout");
    let status_args: Vec<std::ffi::OsString> =
        [git.as_os_str(), "status".as_ref(), "--porcelain".as_ref()]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
    let status = executor.execute(ExecOptions::new(
        &status_args,
        &launch.cwd,
        Duration::from_secs(5),
    ))?;
    assert_eq!(status.termination, Termination::Exit(0));
    assert!(
        status.stdout.bytes.is_empty(),
        "snapshot status: {:?}",
        status.stdout.bytes
    );
    let moved_args: Vec<std::ffi::OsString> = [
        git.as_os_str(),
        "commit".as_ref(),
        "--allow-empty".as_ref(),
        "-qm".as_ref(),
        "move".as_ref(),
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();
    let env = provenant_os::fixture::git_env();
    let mut options = ExecOptions::new(&moved_args, &source, Duration::from_secs(5));
    options.env = Some(&env);
    let moved = executor.execute(options)?;
    assert_eq!(moved.termination, Termination::Exit(0));
    let historical = prepare_command(
        &registry,
        &task,
        &paths,
        None,
        Some(&|_| Ok(fake.clone())),
        "command",
        "fake",
    )?;
    assert_eq!(
        std::fs::read(historical.cwd.join("subject"))?,
        b"verified checkout"
    );
    // An exception that would grant writes into the live checkout cannot be
    // carried into an isolated source view.
    std::fs::create_dir(source.join("mutable"))?;
    let project_state = state
        .join("projects")
        .join(binding.project_id().to_string());
    std::fs::create_dir_all(&project_state)?;
    std::fs::set_permissions(&project_state, std::fs::Permissions::from_mode(0o700))?;
    let policy = project_state.join("read-only.json");
    std::fs::write(&policy, r#"{"readOnlyWritable":["mutable"]}"#)?;
    std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o600))?;
    let refused = prepare_command(
        &registry,
        &task,
        &paths,
        None,
        Some(&|_| Ok(fake.clone())),
        "command",
        "fake",
    )
    .err()
    .ok_or("live-source write exception was accepted")?;
    assert!(
        refused
            .to_string()
            .contains("read-only project write policy"),
        "{refused}"
    );
    std::fs::remove_file(policy)?;
    // Replacing the path with another registered worktree at the same head
    // must not silently replace the source selected at admission.
    let moved_path = base.join("moved-source");
    let move_args = vec![
        git.clone().into_os_string(),
        "worktree".into(),
        "move".into(),
        source.clone().into_os_string(),
        moved_path.into_os_string(),
    ];
    let moved = executor.execute(ExecOptions::new(
        &move_args,
        &project,
        Duration::from_secs(5),
    ))?;
    assert_eq!(moved.termination, Termination::Exit(0));
    let added = executor.execute(ExecOptions::new(
        &added_args,
        &project,
        Duration::from_secs(5),
    ))?;
    assert_eq!(added.termination, Termination::Exit(0));
    assert!(
        source_cwd(&registry, &task)
            .unwrap_err()
            .to_string()
            .contains("identity changed")
    );
    Ok(())
}

#[test]
fn writer_preparation_warning_names_setting_and_origin() {
    let mut profile = provenant_records::run::HarnessProfile::default();
    let default = super::dependency_preparation_warning("missing pnpm".into(), true, &profile);
    assert!(default.contains("lanes.prepare_deps=true (compiled default)"));
    assert!(default.contains("pnpm install --frozen-lockfile` in the worktree"));
    profile.name = "focused".into();
    profile
        .knobs
        .insert("lanes.prepare_deps".into(), true.into());
    let configured = super::dependency_preparation_warning("missing pnpm".into(), true, &profile);
    assert!(configured.contains("lanes.prepare_deps=true (sealed profile focused)"));
    assert!(configured.contains("lanes.prepare_deps=false"));
}

#[test]
fn write_grant_limit_reports_configured_value_and_origin() -> Result<(), Box<dyn std::error::Error>>
{
    use provenant_run::Providers;
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let checkout = temp.path().join("checkout");
    let state = temp.path().join("state");
    for path in [&home, &checkout, &state] {
        std::fs::create_dir_all(path)?;
    }
    let mut inputs = provenant_core::RootInputs::new(home.clone(), checkout.clone());
    inputs.state_dir = Some(state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let registry = Registry {
        roots: Some(&roots),
        ..Registry::default()
    };
    let policy = provenant_records::policy::Policy::default();
    let default = registry.write_grant_limit(&policy);
    assert_eq!(default.bytes, provenant_records::run::MAX_WRITE_GRANT_BYTES);
    assert_eq!(
        default.origin,
        provenant_records::diagnostic::Layer::Default
    );
    std::fs::write(
        state.join("config.toml"),
        "schema_version=1\n[domains.run]\nwrite_grant_limit_bytes=1048576\n",
    )?;
    let configured = registry.write_grant_limit(&policy);
    assert_eq!(configured.bytes, 1048576);
    assert_eq!(
        configured.origin,
        provenant_records::diagnostic::Layer::Host
    );
    Ok(())
}

#[test]
fn opencode_continuation_copies_a_linked_host_config_directory()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_core::{AttemptId, Digest};
    let temp = tempfile::tempdir()?;
    let base = std::fs::canonicalize(temp.path())?;
    let state_root = base.join("state");
    let attempt_id = AttemptId::from_bytes([11; 16]);
    let candidate = state_root
        .join("attempts")
        .join(attempt_id.to_string())
        .join("provider-state")
        .join("candidate-0");
    std::fs::create_dir_all(candidate.join("data/opencode"))?;
    let session = "fixture-session";
    let db = rusqlite::Connection::open(candidate.join("data/opencode/opencode.db"))?;
    db.execute("CREATE TABLE session_v2 (id TEXT PRIMARY KEY)", [])?;
    db.execute("INSERT INTO session_v2 (id) VALUES (?1)", [session])?;
    drop(db);
    // An ordinary host config directory mirrored into the private config as a
    // link, carrying a regular setting and a nested link of its own.
    let host_config = base.join("host-config/theme");
    std::fs::create_dir_all(&host_config)?;
    std::fs::write(host_config.join("config.json"), "{\"theme\":\"fixture\"}")?;
    let shared = base.join("host-config/shared.json");
    std::fs::write(&shared, "shared")?;
    std::os::unix::fs::symlink(&shared, host_config.join("shared.json"))?;
    let private_config = candidate.join("config/opencode");
    std::fs::create_dir_all(&private_config)?;
    std::os::unix::fs::symlink(&host_config, private_config.join("theme"))?;

    let prior: run::AttemptRecord = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "attempt_id": attempt_id,
        "key": {"project": "0123456789abcdef0123456789abcdef", "graph": "fixture", "node": "node", "attempt": 1},
        "project_id": "0123456789abcdef0123456789abcdef",
        "attempt_number": 1, "revision": 1, "generation": 0,
        "requested_route": {"kind": "model", "provider": "opencode", "model": "fixture-model"},
        "applied_route": {"provider": "opencode", "model": "opencode/fixture-model", "account_key": "fixture-account", "sandbox": {"effective": false}},
        "authority_digest": Digest::from_bytes([0; 32]), "read_only_writable": [], "protected_paths": [], "trace": {},
        "session": session, "queued_at": "2026-10-25T00:00:00.000000Z",
        "state": {"state": "queued"}, "usage": {},
        "prompt": {"path": {"encoding": "utf8", "path": "prompt.txt"}, "digest": provenant_records::FileDigest::from_bytes([0; 32]), "bytes": 0, "complete": true, "redacted": false}
    }))?;
    let mut route = codex_resolved_route("fixture-model", Some("fixture-account"));
    route.adapter = "opencode".into();
    let child_state = base.join("child/provider-state/candidate-0");
    std::fs::create_dir_all(&child_state)?;
    let access = provenant_records::LaneAccessReceipt {
        access: provenant_records::LaneAccess::Host,
        source: provenant_records::Layer::Default,
        key: "lanes.access".into(),
        extra: Default::default(),
    };
    let continuation = continuation_for_policy(
        &prior,
        &route,
        "fixture",
        ContinuationState {
            state_root: &state_root,
            config_root: &state_root,
            private_state: &child_state,
            lane_access: Some(&access),
        },
        &Default::default(),
        None,
    )?;
    assert_eq!(continuation.session(), session);
    let copied = child_state.join("config/opencode/theme");
    assert!(
        copied.is_dir(),
        "the linked config directory is copied as a directory"
    );
    assert_eq!(
        std::fs::read_to_string(copied.join("config.json"))?,
        "{\"theme\":\"fixture\"}"
    );
    let nested = std::fs::symlink_metadata(copied.join("shared.json"))?;
    assert!(
        nested.file_type().is_symlink(),
        "links inside the copied directory are kept as links"
    );
    assert_eq!(
        std::fs::read_to_string(copied.join("shared.json"))?,
        "shared"
    );
    Ok(())
}

// Spec: docs/specs/supervisor.md#host-inventory-problems-stay-local
#[test]
fn launch_inventory_skips_a_registered_project_whose_common_directory_is_gone()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let base = std::fs::canonicalize(temp.path())?;
    let home = base.join("home");
    let source = base.join("source");
    let state = base.join("state");
    for path in [&home, &source, &state] {
        std::fs::create_dir(path)?;
    }
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let mut inputs = provenant_core::RootInputs::new(home, source.clone());
    inputs.state_dir = Some(state);
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;

    let project = base.join("deleted-project");
    std::fs::create_dir(&project)?;
    provenant_os::fixture::run_git(&project, &["init", "-q"])?;
    provenant_os::fixture::run_git(&project, &["commit", "--allow-empty", "-qm", "base"])?;
    let binding = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::new(project.join(".git"))?,
    )?;
    std::fs::remove_dir_all(&project)?;

    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let registry = Registry {
        roots: Some(&roots),
        ..Default::default()
    };
    let (protected, warnings) = protected_worktrees(&registry, &source, &git)?;
    assert!(
        warnings.is_empty(),
        "a vanished project has nothing to protect: {warnings:?}"
    );
    assert!(
        !protected
            .iter()
            .any(|grant| grant.path.starts_with(&project)),
        "no grant may name the deleted project"
    );
    assert!(!binding.common_dir_present());
    Ok(())
}

// Spec: docs/specs/supervisor.md#host-inventory-problems-stay-local
#[test]
fn launch_inventory_warns_and_protects_the_root_of_an_unreadable_registered_project()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let base = std::fs::canonicalize(temp.path())?;
    let home = base.join("home");
    let source = base.join("source");
    let state = base.join("state");
    for path in [&home, &source, &state] {
        std::fs::create_dir(path)?;
    }
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let mut inputs = provenant_core::RootInputs::new(home, source.clone());
    inputs.state_dir = Some(state);
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;

    // A present .git directory with no repository inside: the binding is real,
    // but Git cannot resolve its layout.
    let project = base.join("unreadable-project");
    let common = project.join(".git");
    std::fs::create_dir_all(&common)?;
    provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(&common)?)?;

    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let registry = Registry {
        roots: Some(&roots),
        ..Default::default()
    };
    let (protected, warnings) = protected_worktrees(&registry, &source, &git)?;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(&common.to_string_lossy().to_string()));
    assert!(
        protected
            .iter()
            .any(|grant| grant.path == project && grant.scope == PathScope::Subtree),
        "the unreadable project's root is protected: {protected:?}"
    );
    Ok(())
}
