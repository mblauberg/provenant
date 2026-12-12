fn cargo_home_path(spec: &LaunchSpec) -> std::path::PathBuf {
    let receipt = spec.cargo_home_receipt();
    let path = std::path::PathBuf::from(receipt["path"].as_str().expect("Cargo home receipt path"));
    let values: Vec<_> = spec
        .env
        .iter()
        .filter(|(key, _)| key == "CARGO_HOME")
        .collect();
    assert_eq!(values.len(), 1, "one host Cargo home selector");
    assert_eq!(std::path::Path::new(&values[0].1), path);
    path
}

fn assert_cargo_credentials_ungranted(spec: &LaunchSpec) {
    use provenant_confinement::permissions::{PathGrant, PathScope};
    let home = cargo_home_path(spec);
    let reads: Vec<_> = spec
        .profile
        .spec
        .runtime_reads
        .iter()
        .chain(
            spec.profile
                .spec
                .authentication
                .iter()
                .flat_map(|grant| &grant.roots),
        )
        .collect();
    let writes: Vec<_> = spec
        .profile
        .spec
        .tool_writes
        .iter()
        .chain(&spec.profile.spec.state_writes)
        .chain(
            spec.profile
                .spec
                .authentication
                .iter()
                .flat_map(|grant| &grant.in_place_writes),
        )
        .collect();
    for name in provenant_core::CARGO_CREDENTIAL_FILES {
        let credential = PathGrant {
            path: home.join(name),
            scope: PathScope::Exact,
        };
        assert!(
            reads.iter().all(|grant| !grant.overlaps(&credential)),
            "Cargo credential read grant: {credential:?}"
        );
        assert!(
            writes.iter().all(|grant| !grant.overlaps(&credential)),
            "Cargo credential write grant: {credential:?}"
        );
    }
}

/// The Cargo home grants follow the binding's declared access: tracking files
/// always, the source stores exactly when source writes are on, nothing else.
fn assert_declared_cargo_access(spec: &LaunchSpec) {
    let binding = spec.cargo_home().expect("finalised Cargo binding");
    let home = cargo_home_path(spec);
    let receipt = spec.cargo_home_receipt();
    assert_eq!(receipt["source_writes"], binding.source_writes);
    let writes = &spec.profile.spec.tool_writes;
    let declared: Vec<_> = binding.writes().collect();
    for grant in binding.tracking().chain(binding.source_writes()) {
        assert!(
            writes.contains(&grant),
            "declared Cargo write grant missing: {grant:?}"
        );
    }
    for grant in writes.iter().filter(|grant| grant.path.starts_with(&home)) {
        assert!(
            declared.contains(grant),
            "undeclared Cargo home write grant: {grant:?}"
        );
    }
    if !binding.source_writes {
        for source in binding.sources() {
            assert!(
                writes.iter().all(|grant| !grant.overlaps(&source)),
                "Cargo source write grant while source writes are off: {source:?}"
            );
        }
    }
    assert_cargo_credentials_ungranted(spec);
}

#[test]
fn agy_individual_quota_is_quota_limited_until_its_stated_reset() -> Result<(), ProviderError> {
    let exit = ExitObservation {
        code: Some(1),
        ..EXIT
    };
    let result = |error: &str| {
        serde_json::json!({"event":"result","result":{
            "conversation_id":"","status":"ERROR","response":"","error":error,
            "usage":{"input_tokens":0,"output_tokens":0}}})
        .to_string()
            + "\n"
    };
    for (message, resets_in_seconds) in [
        (
            "429: Individual quota reached for gemini-3.8-flash. Resets in 7h23m.",
            Some(26_580),
        ),
        (
            "Individual quota reached. Resets in 2d 5m 30s",
            Some(173_130),
        ),
        ("Individual quota reached. Resets in 1w", Some(604_800)),
        ("Individual quota reached. Resets in 8d", None),
        ("Individual quota reached. Resets in 0m", None),
        ("INDIVIDUAL QUOTA REACHED", None),
        // The wait comes only from the closing suffix.
        ("Individual quota reached (Resets in 7d) for now", None),
        ("Individual quota reached. Resets in 7h23m, try later", None),
    ] {
        let (events, outcome) = replay(&agy::Agy, &result(message), exit)?;
        assert_eq!(outcome.status(), OutcomeStatus::Refused, "{message}");
        assert!(
            events.contains(&ProviderEvent::QuotaLimited {
                message: message.into(),
                pool: None,
                resets_in_seconds,
            }),
            "{message}"
        );
    }
    // A bare 429 may be a per-minute rate limit, not a spent quota, and only an
    // error that opens with the refusal is one.
    for message in [
        "429",
        "429 Too Many Requests",
        "RESOURCE_EXHAUSTED",
        "429 RESOURCE_EXHAUSTED: Quota exceeded for requests per minute",
        "upstream error",
        r#"Invalid prompt: "quota reached. Resets in 7d""#,
        r#"Invalid prompt: "Individual quota reached. Resets in 7d""#,
        "tool failed: Individual quota reached while reading notes, Resets in 7d",
        "4290: Individual quota reached. Resets in 7d",
    ] {
        let (events, outcome) = replay(&agy::Agy, &result(message), exit)?;
        assert_eq!(outcome.status(), OutcomeStatus::Failed, "{message}");
        assert!(events.contains(&ProviderEvent::Error), "{message}");
    }
    Ok(())
}
#[test]
fn agy_overload_is_typed_capacity_not_a_generic_failure() -> Result<(), ProviderError> {
    let exit = ExitObservation {
        code: Some(1),
        ..EXIT
    };
    let result = |error: &str| {
        serde_json::json!({"event":"result","result":{
            "conversation_id":"c","status":"ERROR","response":"","error":error,
            "usage":{"input_tokens":0,"output_tokens":0}}})
        .to_string()
            + "\n"
    };
    for message in [
        "The model is overloaded. Please try again later.",
        "503: The model is overloaded. Please try again later.",
        "503 Service Unavailable: The model is overloaded.",
        "UNAVAILABLE: model is overloaded",
    ] {
        let (events, outcome) = replay(&agy::Agy, &result(message), exit)?;
        assert_eq!(outcome.status(), OutcomeStatus::Refused, "{message}");
        assert!(
            events.contains(&ProviderEvent::ModelOverloaded {
                message: message.into()
            }),
            "{message}"
        );
    }
    for message in [
        "503",
        "upstream error",
        r#"Invalid prompt: "The model is overloaded""#,
    ] {
        let (events, outcome) = replay(&agy::Agy, &result(message), exit)?;
        assert_eq!(outcome.status(), OutcomeStatus::Failed, "{message}");
        assert!(events.contains(&ProviderEvent::Error), "{message}");
    }
    Ok(())
}
#[test]
fn codex_usage_limit_is_quota_limited() -> Result<(), ProviderError> {
    let raw = r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit.","codex_error_info":"usage_limit_exceeded"}}"#;
    let (events, outcome) = replay(&codex::Codex, &format!("{raw}\n"), EXIT)?;
    assert_eq!(outcome.status(), OutcomeStatus::Refused);
    assert!(events.contains(&ProviderEvent::QuotaLimited {
        message: "You've hit your usage limit.".into(),
        pool: Some(provenant_quota::ACCOUNT_ROUTE.into()),
        resets_in_seconds: None,
    }));
    Ok(())
}
#[test]
fn codex_usage_limit_text_without_error_info_is_quota_limited() -> Result<(), ProviderError> {
    // Codex exec reports a spent plan as an error and a failed turn whose
    // only evidence is the message.
    let message = "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again later.";
    let raw = format!(
        "{}\n{}\n",
        serde_json::json!({"type": "error", "message": message}),
        serde_json::json!({"type": "turn.failed", "error": {"message": message}}),
    );
    let (events, outcome) = replay(&codex::Codex, &raw, EXIT)?;
    assert_eq!(outcome.status(), OutcomeStatus::Refused);
    assert!(events.contains(&ProviderEvent::QuotaLimited {
        message: message.into(),
        pool: Some(provenant_quota::ACCOUNT_ROUTE.into()),
        resets_in_seconds: None,
    }));
    assert!(!events.contains(&ProviderEvent::Error), "{events:?}");
    Ok(())
}
#[test]
fn terminal_answer_and_nonzero_exit_remain_separate_facts() -> Result<(), Box<dyn std::error::Error>>
{
    let exit = ExitObservation {
        code: Some(1),
        ..EXIT
    };
    for (raw, terminal) in [(fixture!("codex/success.jsonl"), true), ("", false)] {
        let outcome = replay(&codex::Codex, raw, exit)?.1;
        assert_eq!(outcome.status(), OutcomeStatus::Failed);
        assert_eq!(outcome.terminal_event_seen(), terminal);
        assert_eq!(outcome.exit(), exit);
        let record = serde_json::to_value(&outcome)?;
        assert_eq!(
            record.get("terminal_event_seen"),
            Some(&serde_json::Value::Bool(terminal))
        );
        assert_eq!(record.get("exit"), Some(&serde_json::to_value(exit)?));
    }
    Ok(())
}
#[test]
fn settlement_follows_the_declared_terminal_event() -> Result<(), ProviderError> {
    // The command row declares terminal_event = Absent: a clean process exit is
    // the contract, but no provider terminal event is claimed. The fabricated
    // terminal for raw output is gone, so `terminal_event_seen()` is false here.
    for (exit, expected) in [
        (EXIT, OutcomeStatus::Success),
        (
            ExitObservation {
                code: Some(7),
                ..EXIT
            },
            OutcomeStatus::Failed,
        ),
        (
            ExitObservation {
                timed_out: true,
                ..EXIT
            },
            OutcomeStatus::Partial,
        ),
    ] {
        let outcome = replay(&command::Command, "some output\n", exit)?.1;
        assert_eq!(outcome.status(), expected, "exit={exit:?}");
        assert!(
            !outcome.terminal_event_seen(),
            "raw output claims no provider terminal event"
        );
    }
    // A JSONL row declares terminal_event = Weak: a clean exit without a
    // provider terminal event stays Partial.
    let outcome = replay(&codex::Codex, "{\"type\":\"turn.started\"}\n", EXIT)?.1;
    assert_eq!(outcome.status(), OutcomeStatus::Partial);
    assert!(!outcome.terminal_event_seen());
    Ok(())
}
#[test]
fn refusal_does_not_claim_authentication_required() -> Result<(), ProviderError> {
    let mut stream = StreamState::new("claude", |_| Ok(vec![ProviderEvent::Refusal]), &provenant_records::policy::Policy::default());
    claude::Claude.observe(&mut stream, b"refusal\n")?;
    assert_eq!(claude::Claude.account(&stream)?, AccountDetection::Unknown);
    assert_eq!(
        claude::Claude.finish(stream, EXIT)?.status(),
        OutcomeStatus::Refused
    );
    Ok(())
}
#[test]
fn failed_chunk_retains_earlier_decoded_events_for_finish() -> Result<(), ProviderError> {
    let mut stream = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    let raw = b"{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"kept\"}}\ninvalid\n";
    assert!(matches!(
        codex::Codex.observe(&mut stream, raw),
        Err(ProviderError::MalformedFrame { line: 2 })
    ));
    let outcome = codex::Codex.finish(stream, EXIT)?;
    assert_eq!(
        outcome.final_events(),
        &[
            ProviderEvent::MessageStart,
            ProviderEvent::Text("kept".into())
        ]
    );
    assert_eq!(outcome.status(), OutcomeStatus::Malformed);
    Ok(())
}
#[test]
fn observe_bounds_pending_lines_instead_of_whole_chunks() -> Result<(), ProviderError> {
    let mut stream = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    let raw = "{\"type\":\"turn.started\"}\n".repeat(50_000);
    assert!(raw.len() > 1_048_576);
    assert!(
        codex::Codex
            .observe(&mut stream, raw.as_bytes())?
            .is_empty()
    );
    assert_eq!(
        codex::Codex.finish(stream, EXIT)?.status(),
        OutcomeStatus::Partial
    );
    Ok(())
}
#[test]
fn every_recording_decodes_its_terminal_and_process_evidence() -> Result<(), ProviderError> {
    let cases: &[(&dyn Adapter, &str, ExitObservation, OutcomeStatus)] = &[
        (
            &codex::Codex,
            fixture!("codex/success.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &codex::Codex,
            fixture!("codex/failure.jsonl"),
            ExitObservation {
                code: Some(1),
                ..EXIT
            },
            OutcomeStatus::Failed,
        ),
        (
            &codex::Codex,
            fixture!("codex/partial.jsonl"),
            ExitObservation {
                code: None,
                timed_out: true,
            },
            OutcomeStatus::Partial,
        ),
        (
            &claude::Claude,
            fixture!("claude/fresh.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &claude::Claude,
            fixture!("claude/resume.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &claude::Claude,
            fixture!("claude/direct-model.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &claude::Claude,
            fixture!("claude/model-mismatch.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &claude::Claude,
            fixture!("claude/structured-error.jsonl"),
            ExitObservation {
                code: Some(1),
                ..EXIT
            },
            OutcomeStatus::Refused,
        ),
        (
            &cursor::Cursor,
            fixture!("cursor/fresh.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &cursor::Cursor,
            fixture!("cursor/resume.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &agy::Agy,
            fixture!("agy/success.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &agy::Agy,
            fixture!("agy/error.jsonl"),
            ExitObservation {
                code: Some(1),
                ..EXIT
            },
            OutcomeStatus::Failed,
        ),
        (
            &opencode::OpenCode,
            fixture!("opencode/unversioned-success.jsonl"),
            EXIT,
            OutcomeStatus::Success,
        ),
        (
            &opencode::OpenCode,
            fixture!("opencode/error.jsonl"),
            ExitObservation {
                code: Some(1),
                ..EXIT
            },
            OutcomeStatus::Failed,
        ),
        (
            &opencode::OpenCode,
            fixture!("opencode/step-finish-nonzero.jsonl"),
            ExitObservation {
                code: Some(130),
                ..EXIT
            },
            OutcomeStatus::Failed,
        ),
    ];
    for (adapter, recording, exit, expected) in cases {
        assert_eq!(
            replay(*adapter, recording, *exit)?.1.status(),
            *expected,
            "{}",
            adapter.id()
        );
    }
    // A terminal answer cannot turn a nonzero exit into success. In particular,
    // the unversioned OpenCode recording cannot enable its v2 exception.
    for adapter in [&codex::Codex as &dyn Adapter, &opencode::OpenCode] {
        let recording = if adapter.id() == "codex" {
            fixture!("codex/success.jsonl")
        } else {
            fixture!("opencode/unversioned-success.jsonl")
        };
        assert_eq!(
            replay(
                adapter,
                recording,
                ExitObservation {
                    code: Some(1),
                    ..EXIT
                }
            )?
            .1
            .status(),
            OutcomeStatus::Failed
        );
    }
    assert_eq!(
        replay(
            &agy::Agy,
            fixture!("agy/success.jsonl"),
            ExitObservation {
                timed_out: true,
                ..EXIT
            }
        )?
        .1
        .status(),
        OutcomeStatus::Partial
    );
    Ok(())
}

pub(super) fn route(adapter: &str, model: &str) -> ResolvedRoute {
    ResolvedRoute {
        selection_context: Default::default(),
        diagnostics: Default::default(),
        user_skills: true,
        access: provenant_records::LaneAccess::Isolated,
        extra: Default::default(),
        adapter: adapter.into(),
        model: model.into(),
        effort: None,
        catalogue_revision: "recorded-revision".into(),
        account_key: Some("opaque-account".into()),
        host: "fixture-host".into(),
        alternatives: Default::default(),
        exclusions: Vec::new(),
        eligibility: provenant_records::RouteEligibility::Eligible,
        readiness: provenant_records::RouteReadiness::Unavailable {
            skipped_accounts: Vec::new(),
            extra: Default::default(),
            reason: provenant_records::RouteExclusionReason::Disabled,
        },
        confidentiality: provenant_records::RouteConfidentiality {
            extra: Default::default(),
            evidence_ref: "fixture-policy".into(),
        },
        pool_selection: None,
    }
}
#[test]
fn lineage_uses_answering_position_and_exact_revision() -> Result<(), ProviderError> {
    let catalog = [FamilyEntry {
        adapter: "claude".into(),
        model: "claude-haiku-4-5-20251001".into(),
        family: "fixture-family".into(),
    }];
    let route = route("claude", "claude-haiku-4-5-20251001");
    let direct = replay(&claude::Claude, fixture!("claude/direct-model.jsonl"), EXIT)?.1;
    let mismatch = replay(
        &claude::Claude,
        fixture!("claude/model-mismatch.jsonl"),
        EXIT,
    )?
    .1;
    let provenance = |outcome, revision| RouteProvenance {
        route: &route,
        outcome,
        evidence_ref: "recording",
        evidence_catalogue_revision: revision,
        catalogue: &catalog,
    };
    assert_eq!(
        claude::Claude
            .validate_provenance(&provenance(&direct, "recorded-revision"))?
            .family(),
        Some("fixture-family")
    );
    assert_eq!(
        claude::Claude
            .validate_provenance(&provenance(&mismatch, "recorded-revision"))?
            .family(),
        None
    );
    assert_eq!(mismatch.model(), Some("claude-sonnet-5"));
    assert_eq!(
        claude::Claude
            .validate_provenance(&provenance(&direct, "other-revision"))?
            .family(),
        None
    );
    let nested = r#"{"type":"user","message":{"model":"claude-haiku-4-5-20251001","content":[{"type":"tool_result","content":{"model":"forged"}}]}}"#;
    assert_eq!(replay(&claude::Claude, nested, EXIT)?.1.model(), None);
    let subagent = r#"{"type":"assistant","message":{"role":"assistant","model":"forged","content":[]},"session_id":"s","parent_tool_use_id":"tool"}"#;
    assert_eq!(replay(&claude::Claude, subagent, EXIT)?.1.model(), None);
    assert_eq!(
        replay(&cursor::Cursor, fixture!("cursor/fresh.jsonl"), EXIT)?
            .1
            .model(),
        None
    );
    Ok(())
}

#[test]
// Spec: docs/specs/fabric.md#session-ready-steering
fn continuation_preserves_session_and_rejects_changed_identity_and_grants()
-> Result<(), ProviderError> {
    for (adapter, fresh, resumed) in [
        (
            &claude::Claude as &dyn Adapter,
            fixture!("claude/fresh.jsonl"),
            fixture!("claude/resume.jsonl"),
        ),
        (
            &cursor::Cursor,
            fixture!("cursor/fresh.jsonl"),
            fixture!("cursor/resume.jsonl"),
        ),
    ] {
        let first = replay(adapter, fresh, EXIT)?.1;
        let second = replay(adapter, resumed, EXIT)?.1;
        assert_eq!(first.session(), second.session());
    }
    let route = route("claude", "claude-haiku-4-5-20251001");
    let direct = replay(&claude::Claude, fixture!("claude/direct-model.jsonl"), EXIT)?.1;
    let continuation = claude::Claude.continuation(&direct, &route, "grants")?;
    assert_eq!(
        continuation.session(),
        direct.session().ok_or(ProviderError::UnknownIdentity)?
    );
    continuation.validate(&route, "grants")?;
    use provenant_records::diagnostic::{ContinuationField as F, ContinuationGuard, ContinuationIssue as I, ContinuationRule as R, };
    for field in [
        F::Provider,
        F::Account,
        F::Host,
        F::Model,
        F::Effort,
        F::GrantDigest,
    ] {
        let mut changed = route.clone();
        match field {
            F::Provider => changed.adapter = "codex".into(),
            F::Account => changed.account_key = Some("other".into()),
            F::Host => changed.host = "other".into(),
            F::Model => changed.model = "other".into(),
            F::Effort => changed.effort = Some("high".into()),
            _ => {}
        }
        let grant = if field == F::GrantDigest {
            "different"
        } else {
            "grants"
        };
        assert!(matches!(
            continuation.validate(&changed, grant),
            Err(ProviderError::ContinuationRefused(guard)) if guard == ContinuationGuard { rule: R::Contract, field, issue: I::Mismatch }
        ));
    }
    // Codex's exec stream never names a model, so its continuation pins the
    // requested one; an adapter that reports models must have reported it.
    let codex = replay(&codex::Codex, fixture!("codex/success.jsonl"), EXIT)?.1;
    codex::Codex
        .continuation(&codex, &self::route("codex", "requested"), "grants")?
        .validate(&self::route("codex", "requested"), "grants")?;
    let unanswered = replay(
        &claude::Claude,
        fixture!("claude/live-auth-required.jsonl"),
        EXIT,
    )?
    .1;
    // The auth-required stream names a session but no answering model.
    assert!(matches!(
        claude::Claude.continuation(&unanswered, &route, "grants"),
        Err(ProviderError::ContinuationRefused(ContinuationGuard {
            field: F::Model,
            issue: I::Missing,
            ..
        }))
    ));
    Ok(())
}

#[test]
fn expected_continuation_session_is_not_observed_without_a_provider_frame()
-> Result<(), ProviderError> {
    let mut matching =
        codex::Codex.stream_for_continuation("retained-thread", "requested-model", &provenant_records::policy::Policy::default())?;
    codex::Codex.observe(
        &mut matching,
        b"{\"type\":\"thread.started\",\"thread_id\":\"retained-thread\"}\n",
    )?;
    assert_eq!(
        codex::Codex.finish(matching, EXIT)?.session(),
        Some("retained-thread")
    );

    let fresh = codex::Codex.stream_for_continuation("retained-thread", "requested-model", &provenant_records::policy::Policy::default())?;
    assert_eq!(
        codex::Codex.finish(fresh, EXIT)?.session(),
        None,
        "the expectation must not be returned as child evidence"
    );

    let mut wrong = codex::Codex.stream_for_continuation("retained-thread", "requested-model", &provenant_records::policy::Policy::default())?;
    assert!(matches!(
        codex::Codex.observe(
            &mut wrong,
            b"{\"type\":\"thread.started\",\"thread_id\":\"fresh-thread\"}\n"
        ),
        Err(ProviderError::IdentityMismatch)
    ));
    Ok(())
}

// Spec: docs/specs/fabric.md#session-ready-steering
#[test]
fn final_incomplete_and_invalid_frames_keep_their_line_number() -> Result<(), ProviderError> {
    for eof_hook in [false, true] {
        for fragment in [b"{\"type\":".as_slice(), b"{broken}".as_slice()] {
            for width in 1..=fragment.len() {
                let mut state = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
                codex::Codex.observe(&mut state, b"{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}\n\n")?;
                for chunk in fragment.chunks(width) { codex::Codex.observe(&mut state, chunk)?; }
                if eof_hook {
                    assert!(matches!(state.observe_eof_fragment(&[]), Err(ProviderError::MalformedFrame { line: 3 })));
                }
                let outcome = codex::Codex.finish(state, EXIT)?;
                assert_eq!(outcome.status(), OutcomeStatus::Malformed);
                assert_eq!(outcome.protocol_error(), Some(ProviderError::MalformedFrame { line: 3 }.to_string().as_str()));
            }
        }
    }
    Ok(())
}

#[test]
fn codex_oversized_command_output_is_skipped_but_other_oversize_fails_closed()
-> Result<(), ProviderError> {
    // Shape of run 358cbf47 (#1514): a 1.17 MB command_execution item.
    let filler = "x".repeat(1_200_000);
    let big = format!(
        "{{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_20\",\"type\":\"command_execution\",\"command\":\"/bin/zsh -lc 'cat src/main.rs'\",\"aggregated_output\":\"{filler}\",\"exit_code\":0,\"status\":\"completed\"}}}}\n"
    );
    let stream = format!(
        "{{\"type\":\"thread.started\",\"thread_id\":\"t1\"}}\n{big}{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":2}}}}\n"
    );
    let mut state = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    for chunk in stream.as_bytes().chunks(65_536) {
        codex::Codex.observe(&mut state, chunk)?;
    }
    assert_eq!(
        codex::Codex.finish(state, EXIT)?.status(),
        OutcomeStatus::Success
    );
    // An oversized agent_message still fails closed.
    let answer = format!(
        "{{\"type\":\"item.completed\",\"item\":{{\"id\":\"i\",\"type\":\"agent_message\",\"text\":\"{filler}\"}}}}\n"
    );
    let mut state = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    assert!(matches!(
        codex::Codex.observe(&mut state, answer.as_bytes()),
        Err(ProviderError::MalformedFrame { line: 1 })
    ));
    Ok(())
}

#[test]
fn codex_mcp_tool_item_is_skipped_with_a_capture_warning() -> Result<(), ProviderError> {
    // Shape of #4142: an item.completed mcp_tool_call whose result nests a
    // whole JSON payload as text, so the frame passes the line limit.
    let filler = "x".repeat(1_100_000);
    let item = format!(
        "{{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_12\",\"type\":\"mcp_tool_call\",\"server\":\"codex_apps\",\"tool\":\"github.fetch_pr\",\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{filler}\"}}]}}}}}}\n"
    );
    let stream = format!(
        "{{\"type\":\"thread.started\",\"thread_id\":\"t1\"}}\n{item}{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"the review survives\"}}}}\n{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":2}}}}\n"
    );
    let (events, outcome) = replay(&codex::Codex, &stream, EXIT)?;
    assert_eq!(outcome.status(), OutcomeStatus::Success);
    assert!(events.contains(&ProviderEvent::CaptureSkipped {
        line: 2,
        kind: "mcp_tool_call".into()
    }));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderEvent::Text(text) if text == "the review survives"))
    );
    Ok(())
}

#[test]
fn malformed_tool_item_is_skipped_but_a_malformed_answer_is_not() -> Result<(), ProviderError> {
    let stream = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\n",
        "{\"type\":\"item.completed\",\"item\":{\"id\":\"i\",\"type\":\"mcp_tool_call\",\"result\":{broken}\n",
        "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"kept\"}}\n",
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}\n",
    );
    let (events, outcome) = replay(&codex::Codex, stream, EXIT)?;
    assert_eq!(outcome.status(), OutcomeStatus::Success);
    assert!(events.contains(&ProviderEvent::CaptureSkipped {
        line: 2,
        kind: "mcp_tool_call".into()
    }));
    let answer = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\n",
        "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\n",
    );
    assert!(matches!(
        replay(&codex::Codex, answer, EXIT),
        Err(ProviderError::MalformedFrame { line: 2 })
    ));
    Ok(())
}

#[test]
fn malformed_partial_duplicate_overflow_and_identity_conflict_fail_closed()
-> Result<(), ProviderError> {
    for raw in [
        r#"{"type":"thread.started"}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":-1,"output_tokens":0}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":18446744073709551616,"output_tokens":0}}"#,
        r#"{"type":"turn.completed","type":"turn.started"}"#,
        "\u{fffd}",
    ] {
        let mut state = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
        let observed = codex::Codex.observe(&mut state, format!("{raw}\n").as_bytes());
        assert!(matches!(
            observed,
            Err(ProviderError::MalformedFrame { line: 1 })
        ));
        assert_eq!(
            codex::Codex.finish(state, EXIT)?.status(),
            OutcomeStatus::Malformed
        );
    }
    let incomplete = replay(&codex::Codex, "{\"type\":", EXIT)?;
    assert_eq!(incomplete.1.status(), OutcomeStatus::Malformed);
    assert_eq!(
        incomplete.1.protocol_error(),
        Some(ProviderError::MalformedFrame { line: 1 }.to_string().as_str())
    );
    let mut complete_partial = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    assert!(matches!(
        codex::Codex.observe(&mut complete_partial, b"{\n"),
        Err(ProviderError::MalformedFrame { line: 1 })
    ));
    assert_eq!(
        codex::Codex.finish(complete_partial, EXIT)?.status(),
        OutcomeStatus::Malformed
    );
    let mut state = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    assert!(matches!(
        codex::Codex.observe(&mut state, &vec![b'x'; 1_048_577]),
        Err(ProviderError::MalformedFrame { line: 1 })
    ));
    assert_eq!(
        codex::Codex.finish(state, EXIT)?.status(),
        OutcomeStatus::Malformed
    );
    let mut state = codex::Codex.stream(None, &provenant_records::policy::Policy::default())?;
    codex::Codex.observe(
        &mut state,
        b"{\"type\":\"thread.started\",\"thread_id\":\"a\"}\n",
    )?;
    assert!(matches!(
        codex::Codex.observe(
            &mut state,
            b"{\"type\":\"thread.started\",\"thread_id\":\"b\"}\n"
        ),
        Err(ProviderError::IdentityMismatch)
    ));

    let mut state = claude::Claude.stream(None, &provenant_records::policy::Policy::default())?;
    state.expect_model("expected-model");
    let assistant: &[u8] = br#"{"type":"assistant","message":{"role":"assistant","model":"other-model","content":[{"type":"text","text":"answer"}]},"session_id":"s","parent_tool_use_id":null}"#;
    claude::Claude.observe(&mut state, &[assistant, b"\n"].concat())?;
    let result: &[u8] =
        br#"{"type":"result","session_id":"s","subtype":"success","is_error":false,"result":"answer"}"#;
    assert!(matches!(
        claude::Claude.observe(&mut state, &[result, b"\n"].concat()),
        Err(ProviderError::IdentityMismatch)
    ));
    Ok(())
}

#[test]
fn a_wide_integer_echoed_in_an_ignored_frame_does_not_fail_the_stream() -> Result<(), ProviderError>
{
    // Shape of #3111: a tool result echoes a JSON Schema whose bound is u64::MAX
    // printed as a float, which is wider than any i64 or u64.
    let stream = concat!(
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
        "{\"type\":\"user\",\"parent_tool_use_id\":null,\"session_id\":\"s\",\"message\":{\"role\":\"user\",\"content\":[{\"tool_use_id\":\"t\",\"type\":\"tool_result\",\"content\":\"listed\"}]},\"tool_use_result\":{\"schema\":{\"properties\":{\"generation\":{\"maximum\":18446744073709552000,\"minimum\":0,\"type\":\"integer\"}}}}}\n",
        "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"answer\",\"usage\":{\"input_tokens\":10,\"output_tokens\":20}}\n",
    );
    let (events, outcome) = replay(&claude::Claude, stream, EXIT)?;
    assert_eq!(outcome.status(), OutcomeStatus::Success);
    assert!(events.contains(&ProviderEvent::Text("answer".into())));
    assert_eq!(usage_events(&events).len(), 1);
    // The same echo in a Codex item the adapter ignores.
    let stream = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\n",
        "{\"type\":\"item.completed\",\"item\":{\"id\":\"i\",\"type\":\"mcp_tool_call\",\"result\":{\"maximum\":18446744073709552000}}}\n",
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}\n",
    );
    assert_eq!(
        replay(&codex::Codex, stream, EXIT)?.1.status(),
        OutcomeStatus::Success
    );
    // An ignored frame nested deeper than the strict record limit of 64 levels,
    // still within serde_json's own limit, followed by a successful result.
    let deep = format!("{}1{}", "[".repeat(100), "]".repeat(100));
    let stream = format!(
        "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}}\n\
         {{\"type\":\"user\",\"parent_tool_use_id\":null,\"session_id\":\"s\",\"message\":{{\"role\":\"user\",\"content\":[{{\"tool_use_id\":\"t\",\"type\":\"tool_result\",\"content\":\"listed\"}}]}},\"tool_use_result\":{deep}}}\n\
         {{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"answer\"}}\n"
    );
    let (events, outcome) = replay(&claude::Claude, &stream, EXIT)?;
    assert_eq!(outcome.status(), OutcomeStatus::Success);
    assert!(events.contains(&ProviderEvent::Text("answer".into())));
    Ok(())
}

#[test]
fn claude_usage_comes_from_the_result_event() -> Result<(), ProviderError> {
    let stream = concat!(
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
        "{\"type\":\"assistant\",\"session_id\":\"s\",\"parent_tool_use_id\":null,\"message\":{\"model\":\"claude-sonnet-5\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n",
        "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"answer\",\"usage\":{\"input_tokens\":10,\"output_tokens\":20,\"cache_read_input_tokens\":30,\"cache_creation_input_tokens\":40,\"cache_creation\":{\"ephemeral_5m_input_tokens\":15,\"ephemeral_1h_input_tokens\":25}}}\n",
    );
    let (events, _) = replay(&claude::Claude, stream, EXIT)?;
    let usage: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, ProviderEvent::Usage(_)))
        .collect();
    assert_eq!(
        usage,
        [&ProviderEvent::Usage(UsageReport::step(provenant_records::Tokens {
            input: Some(10),
            output: Some(20),
            cache_read: Some(30),
            cache_write: Some(40),
            cache_write_1h: Some(25),
            ..provenant_records::Tokens::default()
        }))]
    );
    // Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
    let total = usage_total(&events, "claude");
    assert_eq!(total.input, Some(10));
    assert_eq!(total.cache_write_1h, Some(25));
    Ok(())
}

#[test]
fn claude_success_that_stopped_for_another_reason_is_an_early_stop() -> Result<(), ProviderError> {
    let result = |extra: &str| {
        format!(
            "{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"answer\"{extra}}}\n"
        )
    };
    let early = |extra: &str| -> Result<Vec<ProviderEvent>, ProviderError> {
        Ok(replay(&claude::Claude, &result(extra), EXIT)?
            .0
            .into_iter()
            .filter(|event| matches!(event, ProviderEvent::EarlyStop { .. }))
            .collect())
    };
    assert!(early(r#","stop_reason":"end_turn","terminal_reason":"completed""#)?.is_empty());
    assert!(early("")?.is_empty());
    assert!(early(r#","stop_reason":null"#)?.is_empty());
    assert_eq!(
        early(r#","stop_reason":"max_tokens","terminal_reason":"completed""#)?,
        [ProviderEvent::EarlyStop {
            reason: "stop_reason max_tokens".into()
        }]
    );
    assert_eq!(
        early(r#","stop_reason":"end_turn","terminal_reason":"max_turns""#)?,
        [ProviderEvent::EarlyStop {
            reason: "terminal_reason max_turns".into()
        }]
    );
    Ok(())
}

fn usage_events(events: &[ProviderEvent]) -> Vec<&ProviderEvent> {
    events
        .iter()
        .filter(|event| matches!(event, ProviderEvent::Usage(_)))
        .collect()
}

/// Fold the adapter's reports the way the CLI does, using the declared
/// semantics, so a recorded fixture's total is checked at the public boundary.
fn usage_total(events: &[ProviderEvent], adapter: &str) -> provenant_records::Tokens {
    let spec = provenant_records::AdapterSpec::get(adapter).expect("declared adapter");
    let mut accumulator = UsageAccumulator::new(spec.launch.usage);
    for event in usage_events(events) {
        let ProviderEvent::Usage(report) = event else {
            panic!("a usage event");
        };
        accumulator.push(report.clone());
    }
    accumulator.total().0
}

#[test]
fn codex_cached_input_is_cache_read_and_leaves_uncached_input() -> Result<(), ProviderError> {
    // Shape of the recorded exec stream: `input_tokens` contains the cached part.
    let stream = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\n",
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":13501,\"cached_input_tokens\":11520,\"cache_write_input_tokens\":1000,\"output_tokens\":5,\"reasoning_output_tokens\":0}}\n",
    );
    let (events, _) = replay(&codex::Codex, stream, EXIT)?;
    assert_eq!(
        usage_events(&events),
        [&ProviderEvent::Usage(UsageReport::step(provenant_records::Tokens {
            input: Some(13501),
            output: Some(5),
            cache_read: Some(11520),
            cache_write: Some(1000),
            ..provenant_records::Tokens::default()
        }))]
    );
    // Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
    let total = usage_total(&events, "codex");
    assert_eq!(total.input, Some(981));
    assert_eq!(total.cache_read, Some(11520));
    Ok(())
}

#[test]
fn codex_usage_without_cache_fields_stays_unknown_and_never_underflows() -> Result<(), ProviderError>
{
    let stream = concat!(
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":2}}\n",
        // A cached count above the input cannot make the remainder negative.
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":5,\"cached_input_tokens\":9,\"output_tokens\":2}}\n",
    );
    let (events, _) = replay(&codex::Codex, stream, EXIT)?;
    assert_eq!(
        usage_events(&events),
        [
            &ProviderEvent::Usage(UsageReport::step(provenant_records::Tokens {
                input: Some(7),
                output: Some(2),
                ..provenant_records::Tokens::default()
            })),
            &ProviderEvent::Usage(UsageReport::step(provenant_records::Tokens {
                input: Some(5),
                output: Some(2),
                cache_read: Some(9),
                ..provenant_records::Tokens::default()
            })),
        ]
    );
    // Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
    let total = usage_total(&events, "codex");
    assert_eq!(total.input, Some(7));
    Ok(())
}

#[test]
fn cursor_cache_tokens_are_recorded_beside_input() -> Result<(), ProviderError> {
    let stream = concat!(
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
        "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"answer\",\"usage\":{\"inputTokens\":10,\"outputTokens\":20,\"cacheReadTokens\":30,\"cacheWriteTokens\":40}}\n",
    );
    let (events, _) = replay(&cursor::Cursor, stream, EXIT)?;
    assert_eq!(
        usage_events(&events),
        [&ProviderEvent::Usage(UsageReport::step(provenant_records::Tokens {
            input: Some(10),
            output: Some(20),
            cache_read: Some(30),
            cache_write: Some(40),
            ..provenant_records::Tokens::default()
        }))]
    );
    // Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
    let total = usage_total(&events, "cursor");
    assert_eq!(total.input, Some(10));
    assert_eq!(total.cache_write, Some(40));
    Ok(())
}

#[test]
fn agy_result_usage_has_only_the_buckets_it_observed() -> Result<(), ProviderError> {
    let stream = concat!(
        r#"{"event":"result","result":{"conversation_id":"c","status":"OK","response":"answer","usage":{"input_tokens":12,"output_tokens":7}}}"#,
        "\n",
    );
    let (events, _) = replay(&agy::Agy, stream, EXIT)?;
    assert_eq!(
        usage_events(&events),
        [&ProviderEvent::Usage(UsageReport::step(provenant_records::Tokens {
            input: Some(12),
            output: Some(7),
            ..provenant_records::Tokens::default()
        }))]
    );
    // Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
    let total = usage_total(&events, "agy");
    assert_eq!(total.input, Some(12));
    assert_eq!(total.cache_read, None);
    Ok(())
}

#[test]
fn claude_answer_is_recorded_once() -> Result<(), ProviderError> {
    let (events, _) = replay(&claude::Claude, fixture!("claude/fresh.jsonl"), EXIT)?;
    let texts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["FIXTURE_USER_OR_PROVIDER_TEXT_001"]);
    Ok(())
}

#[test]
fn cursor_answer_is_recorded_once() -> Result<(), ProviderError> {
    let stream = concat!(
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
        "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"running tools\"}]},\"session_id\":\"s\"}\n",
        "{\"type\":\"tool_call\",\"subtype\":\"started\",\"session_id\":\"s\"}\n",
        "{\"type\":\"tool_call\",\"subtype\":\"completed\",\"session_id\":\"s\"}\n",
        "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"final answer\"}]},\"session_id\":\"s\"}\n",
        "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"final answer\"}\n",
    );
    let (events, outcome) = replay(&cursor::Cursor, stream, EXIT)?;
    let texts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["final answer"]);
    assert_eq!(outcome.status(), OutcomeStatus::Success);

    let (fresh_events, _) = replay(&cursor::Cursor, fixture!("cursor/fresh.jsonl"), EXIT)?;
    let fresh_texts: Vec<_> = fresh_events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(fresh_texts, ["FIXTURE_USER_OR_PROVIDER_TEXT_001"]);

    let fallback_stream = concat!(
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
        "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"fallback answer\"}]},\"session_id\":\"s\"}\n",
        "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"\"}\n",
    );
    let (mut fallback_events, fallback_outcome) = replay(&cursor::Cursor, fallback_stream, EXIT)?;
    fallback_events.extend(fallback_outcome.final_events().iter().cloned());
    assert!(fallback_events.contains(&ProviderEvent::Text("fallback answer".into())));
    assert!(fallback_events.contains(&ProviderEvent::ResultFallback));

    Ok(())
}

#[test]
fn structured_error_outranks_claimed_success_but_quota_prose_is_text() -> Result<(), ProviderError>
{
    let mut state = claude::Claude.stream(None, &provenant_records::policy::Policy::default())?;
    claude::Claude.observe(
        &mut state,
        fixture!("claude/structured-error.jsonl").as_bytes(),
    )?;
    assert_eq!(
        claude::Claude.account(&state)?,
        AccountDetection::AuthRequired
    );
    claude::Claude.observe(&mut state, b"{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"FIXTURE_SESSION_IDENTIFIER_010\",\"result\":\"recovered?\"}\n")?;
    assert_eq!(
        claude::Claude.finish(state, EXIT)?.status(),
        OutcomeStatus::Refused
    );
    let prose = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"quota exhausted, rate limit\"}}\n";
    let (events, outcome) = replay(&codex::Codex, prose, EXIT)?;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderEvent::Text(_)))
    );
    assert_eq!(outcome.status(), OutcomeStatus::Partial);
    let mut state = cursor::Cursor.stream(None, &provenant_records::policy::Policy::default())?;
    cursor::Cursor.observe(&mut state, fixture!("cursor/fresh.jsonl").as_bytes())?;
    // apiKeySource=login identifies a mechanism, not a non-secret account.
    assert_eq!(cursor::Cursor.account(&state)?, AccountDetection::Unknown);
    Ok(())
}

#[test]
fn registry_has_unique_ids_and_matching_quota_sources() -> Result<(), Box<dyn std::error::Error>> {
    let ids: std::collections::BTreeSet<_> = REGISTRY.iter().map(|r| r.adapter.id()).collect();
    assert_eq!(ids.len(), REGISTRY.len(), "duplicate adapter id");
    assert_eq!(
        ids,
        provenant_records::ADAPTER_SPECS
            .iter()
            // Host-native delegates; the feature-gated fixture is injected by its test.
            .filter(|spec| spec.id != provenant_records::Harness::HostNative)
            .filter(|spec| spec.identity.name != "fixture-provider")
            .map(|spec| spec.identity.name)
            .collect()
    );
    for entry in REGISTRY {
        let opencode = entry.adapter.id() == "opencode";
        assert_eq!(
            entry.stdout_decoder.is_some(),
            matches!(entry.adapter.id(), "codex" | "claude" | "opencode")
        );
        assert_eq!(entry.stderr_decoder.is_some(), opencode);
        if let Some(source) = entry.quota_source {
            assert_eq!(source.adapter_id(), entry.adapter.id());
        } else {
            assert!(
                !provenant_records::AdapterSpec::get(entry.adapter.id())
                    .unwrap()
                    .capabilities
                    .launch
                    .model
                    .value
            );
        }
    }
    Ok(())
}

#[test]
fn argv_prompt_limit_counts_utf8_bytes() {
    let default = crate::tests::fixture_policy();
    assert_eq!(
        default.rule("ARGV_PROMPT").rule.strength,
        provenant_records::policy::Strength::Warn
    );
    assert!(Prompt::new("a".repeat(65_536)).check_argv(default).is_ok());
    assert!(
        Prompt::new("a".repeat(65_537))
            .with_argv_limit(
                131_072,
                provenant_records::diagnostic::Layer::Host
            )
            .check_argv(default)
            .is_ok()
    );
    let mut strict = provenant_records::policy::Policy::default();
    strict.overlay(
        &std::collections::BTreeMap::from([(
            "ARGV_PROMPT".into(),
            provenant_records::policy::Strength::Refuse,
        )]),
        provenant_records::Layer::Project,
    );
    assert!(matches!(
        Prompt::new("é".repeat(32_769)).check_argv(&strict),
        Err(ProviderError::PromptTooLarge { .. })
    ));
    assert!(matches!(
        Prompt::new("abcd".into())
            .with_argv_limit(
                3,
                provenant_records::diagnostic::Layer::Host,
            )
            .check_argv(&strict),
        Err(ProviderError::PromptTooLarge { .. })
    ));
}

pub(super) fn read_only_plan(
    root: &str,
    authentication: Option<&str>,
) -> provenant_confinement::ConfinedPlan {
    read_only_plan_protecting(root, authentication, &[])
}

/// A read-only fixture whose `protected` members stand in for the other
/// checkouts a host inventories as protected roots.
pub(super) fn read_only_plan_protecting(
    root: &str,
    authentication: Option<&str>,
    protected: &[&str],
) -> provenant_confinement::ConfinedPlan {
    use provenant_confinement::permissions::{AccessMode, NetworkAccess, PathGrant, PathScope, PlanPermissions, };
    use provenant_confinement::{CodexPolicy, ConfinedPlan, ExtensionPolicy, PlanRequest};
    use provenant_core::{ProjectId, WorkScope};
    let grant = |path: &str| PathGrant {
        path: format!("{root}/{path}").into(),
        scope: PathScope::Subtree,
    };
    ConfinedPlan::new(PlanRequest {
        policy: provenant_records::policy::Policy::default(),
        scope: WorkScope::Project(ProjectId::from_bytes([1; 16])),
        codex: CodexPolicy::Clean,
        extensions: ExtensionPolicy::Deny,
        agy_state: None,
        permissions: PlanPermissions {
            credential_roots: provenant_core::CredentialRoots::for_home(Path::new(root)),
            policy: None,
            read_only: None,
            mode: AccessMode::ReadOnly,
            scratch: grant("scratch"),
            private_state: Some(grant("state")),
            read_roots: vec![grant("repo")],
            protected_roots: protected.iter().map(|path| grant(path)).collect(),
            secret_roots: vec![],
            selected_authentication: authentication.map(Into::into),
            include_continuation: false,
            write_roots: vec![],
            network: NetworkAccess::Provider,
            nested_confinement: false,
        },
    })
    .expect("fixture plan")
}

pub(super) fn fixture_access_plan(
    access: Access,
    authentication: Option<&str>,
    include_continuation: bool,
) -> provenant_confinement::ConfinedPlan {
    use provenant_confinement::permissions::{AccessMode, WorktreeWriteAuthority};
    use provenant_confinement::{CodexPolicy, ConfinedPlan, ExtensionPolicy, PlanRequest};
    let reader = read_only_plan("/fixture", authentication);
    let mut permissions = reader.permissions().clone();
    permissions.credential_roots = provenant_core::CredentialRoots::for_home(Path::new("/fixture/home"));
    permissions.include_continuation = include_continuation;
    if access == Access::WorktreeWrite {
        let authority: WorktreeWriteAuthority = serde_json::from_value(serde_json::json!({
            "git_grants_digest": vec![0; 32],
            "publishing": true,
            "common_git_dir": "/fixture/repo/.git",
            "git_state": {"path": "/fixture/home/Library/Application Support/provenant/worktree-git/fixture", "scope": "subtree"}
        })).expect("fixture authority; no compilation is attempted");
        permissions.mode = AccessMode::WorktreeWrite(Box::new(authority));
    }
    ConfinedPlan::new(PlanRequest {
        policy: provenant_records::policy::Policy::default(),
        scope: reader.scope(),
        permissions,
        codex: CodexPolicy::Clean,
        extensions: ExtensionPolicy::Deny,
        agy_state: None,
    })
    .expect("fixture access plan")
}

const FIXTURE_TOKEN: &str = "fixture-access-token";

pub(super) fn fixture_network_plan(
    access: Access,
    authentication: Option<&str>,
    network: provenant_confinement::permissions::NetworkAccess,
) -> provenant_confinement::ConfinedPlan {
    use provenant_confinement::{CodexPolicy, ConfinedPlan, ExtensionPolicy, PlanRequest};
    let plan = fixture_access_plan(access, authentication, false);
    let mut permissions = plan.permissions().clone();
    permissions.network = network;
    ConfinedPlan::new(PlanRequest {
        policy: provenant_records::policy::Policy::default(),
        scope: plan.scope(),
        permissions,
        codex: CodexPolicy::Clean,
        extensions: ExtensionPolicy::Deny,
        agy_state: None,
    })
    .expect("fixture network plan")
}

#[test]
fn claude_network_on_without_complete_rust_keeps_public_system_tools()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_confinement::permissions::NetworkAccess;
    let prompt = Prompt::new("fixture".into());
    let token = fixture_token();
    let mut route = route("claude", "fixture-model");
    route.account_key = None;
    for installed in [None, Some(".cargo/bin"), Some(".rustup/toolchains")] {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        if let Some(path) = installed {
            std::fs::create_dir_all(home.join(path))?;
        }
        let plan = fixture_network_plan(Access::ReadOnly, None, NetworkAccess::Open);
        let launch = claude::Claude.prepare(PrepareInput {
            home: &home,
            credential_roots: provenant_core::CredentialRoots::for_home(&home),
            ..fixture_input(
                &route,
                &plan,
                &prompt,
                Path::new("/fixture/repo"),
                Some(&token),
            )
        })?;
        assert_eq!(cargo_home_path(&launch), home.join(".cargo"));
        assert_declared_cargo_access(&launch);
        assert!(
            launch
                .profile
                .spec
                .tool_exec_roots
                .contains(&crate::launch::subtree("/fixture/repo"))
        );
        // Only the declared Cargo writes (checked above) reach a reader.
        let declared: Vec<_> = launch
            .cargo_home()
            .expect("Cargo binding")
            .writes()
            .collect();
        assert!(
            launch
                .profile
                .spec
                .tool_writes
                .iter()
                .all(|grant| declared.contains(grant))
        );
        // An incomplete Rust install grants no toolchain: beyond the declared
        // Cargo binding nothing under the Cargo or rustup homes is reachable.
        let binding_reads: Vec<_> = launch
            .cargo_home()
            .expect("Cargo binding")
            .reads()
            .collect();
        for grant in launch
            .profile
            .spec
            .runtime_reads
            .iter()
            .filter(|grant| !binding_reads.contains(grant))
            .chain(&launch.profile.spec.tool_exec_roots)
        {
            assert!(
                !grant.path.starts_with(home.join(".cargo"))
                    && !grant.path.starts_with(home.join(".rustup")),
                "{grant:?}"
            );
        }
        #[cfg(target_os = "macos")]
        assert!(
            launch
                .profile
                .spec
                .runtime_reads
                .contains(&crate::launch::subtree("/private/etc/ssl"))
        );
    }
    Ok(())
}

/// A host without Rust still lets every shell lane run checked-in scripts,
/// read Git's global ignore and attributes, and gives writers Git's helpers.
#[test]
fn rust_less_hosts_keep_repository_execution_in_the_rendered_profile()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_confinement::permissions::NetworkAccess;
    let prompt = Prompt::new("fixture".into());
    let token = fixture_token();
    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let git = home.join(".config/git");
    std::fs::create_dir_all(&git)?;
    std::fs::write(git.join("ignore"), "")?;
    let core = home.join("Cellar/git/1.0/libexec/git-core");
    std::fs::create_dir_all(&core)?;
    let git_executable = home.join("Cellar/git/1.0/bin/git");
    for (adapter, access) in [
        ("claude", Access::ReadOnly),
        ("codex", Access::ReadOnly),
        ("codex", Access::WorktreeWrite),
    ] {
        let mut route = route(adapter, "fixture-model");
        route.account_key = None;
        let authentication = (adapter == "codex").then_some("login");
        let plan = fixture_network_plan(access, authentication, NetworkAccess::Open);
        let mut input = fixture_input(
            &route,
            &plan,
            &prompt,
            Path::new("/fixture/repo"),
            (adapter == "claude").then_some(&token),
        );
        input.home = &home;
        input.credential_roots = provenant_core::CredentialRoots::for_home(&home);
        input.provenant.git = &git_executable;
        let launch = match adapter {
            "claude" => claude::Claude.prepare(input)?,
            _ => crate::codex::Codex.prepare(input)?,
        };
        assert_eq!(cargo_home_path(&launch), home.join(".cargo"));
        assert_declared_cargo_access(&launch);
        let spec = &launch.profile.spec;
        assert!(
            spec.runtime_reads
                .contains(&crate::launch::exact(git.join("ignore"))),
            "{adapter} {access:?}"
        );
        assert_eq!(
            spec.tool_exec_roots
                .contains(&crate::launch::subtree(&core)),
            access == Access::WorktreeWrite,
            "{adapter} {access:?}"
        );
        assert!(
            spec.tool_exec_roots
                .contains(&crate::launch::subtree(Path::new("/fixture/repo"))),
            "{adapter} {access:?}: repository execution grant missing"
        );
    }
    Ok(())
}

// Spec: docs/specs/fabric.md#bounded-graphs-and-route-fallback
#[test]
fn continuation_stream_keeps_the_supplied_policy_snapshot() -> Result<(), ProviderError> {
    use provenant_records::policy::{Policy, Strength};
    let mut policy = Policy::default();
    policy.overlay(&[("STREAM_IDENTITY_MISMATCH".into(), Strength::Refuse)].into(), provenant_records::Layer::Project);
    let stream = codex::Codex.stream_for_continuation("session", "model", &policy)?;
    policy.overlay(&[("STREAM_IDENTITY_MISMATCH".into(), Strength::Warn)].into(), provenant_records::Layer::Project);
    assert_eq!(stream.policy.rule("STREAM_IDENTITY_MISMATCH").rule.strength, Strength::Refuse);
    assert_eq!(stream.policy.rule("STREAM_IDENTITY_MISMATCH").source.layer, provenant_records::Layer::Project);
    Ok(())
}
