use super::*;

fn legacy_bytes(mut value: serde_json::Value) -> Vec<u8> {
    value["schema_version"] = 4.into();
    value["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec()
}

/// Spec: docs/specs/agent-native.md#310-store-migrations
#[test]
fn cutover_isolates_every_graph_content_failure_and_reports_its_code() {
    let fixture = serde_json::to_value(stored_fixture()).unwrap();
    for (case, code) in [
        ("decode", "decode"),
        ("current_bad_digest", "bad_digest"),
        ("unsupported_version", "decode"),
        ("bad_digest", "bad_digest"),
        ("bad_envelope", "bad_envelope"),
        ("bad_prompt_json", "bad_envelope"),
        ("missing_prompt", "bad_envelope"),
        ("invalid_topology", "invalid_topology"),
        ("retired_node_kind", "retired_node_kind"),
    ] {
        let temp = crate::test_support::tempdir().unwrap();
        let project = "01010101010101010101010101010101";
        let directory = temp.path().join("fabric/graphs").join(project);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let good = directory.join("graph-g-test.json");
        std::fs::write(&good, legacy_bytes(fixture.clone())).unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut bad = fixture.clone();
        match case {
            "bad_digest" => bad["checkpoint"]["plan_digest"] = "sha256:stale".into(),
            "bad_envelope" => bad["checkpoint"]["nodes"][0]["state"] = "not_a_state".into(),
            "invalid_topology" => bad["execution"]["document"]["nodes"] = serde_json::json!([]),
            "retired_node_kind" => {
                bad["execution"]["document"]["nodes"][0]["kind"] = "decide".into()
            }
            "missing_prompt" => {
                bad["execution"]["document"]["nodes"][0]["prompt"] = serde_json::Value::Null;
                bad["stored_text"] =
                    serde_json::json!({"/execution/document/nodes/0/prompt": "a".repeat(64)});
            }
            _ => {}
        }
        let bytes = match case {
            "decode" => b"{broken".to_vec(),
            "bad_prompt_json" => br#"{"stored_text":broken"#.to_vec(),
            "current_bad_digest" | "unsupported_version" => {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&legacy_bytes(bad)).unwrap();
                value["schema_version"] = if case == "current_bad_digest" {
                    value["digest"] = "sha256:stale".into();
                    CHECKPOINT_SCHEMA_VERSION
                } else {
                    CHECKPOINT_SCHEMA_VERSION + 1
                }
                .into();
                CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec()
            }
            _ => legacy_bytes(bad),
        };
        let bad = directory.join("graph-bad.json");
        std::fs::write(&bad, &bytes).unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o600)).unwrap();

        let report = migrate_store(temp.path()).unwrap();
        let bad_name = format!("{project}/graph-bad.json");
        assert_eq!(
            report.changed,
            vec![format!("{project}/graph-g-test.json")],
            "{code}"
        );
        assert_eq!(report.unverified, vec![bad_name.clone()], "{code}");
        assert_eq!(report.unverified_codes[&bad_name], code);
        assert_eq!(std::fs::read(&bad).unwrap(), bytes, "{code}");
        // The cut-over stores prompts out of line, so read through the store.
        let stored = decode_checkpoint_in(
            &Directory::open_anchor(&directory).unwrap(),
            &std::fs::read(&good).unwrap(),
            "g-test",
        )
        .unwrap();
        stored.validated_view().unwrap();
        assert!(
            !temp
                .path()
                .join("fabric/graphs")
                .join(format!("migrating-{CHECKPOINT_SCHEMA_VERSION}"))
                .exists()
        );
        let again = migrate_store(temp.path()).unwrap();
        assert!(again.changed.is_empty(), "good graph is already current");
        assert_eq!(again.unverified_codes[&bad_name], code);
        assert_eq!(std::fs::read(&bad).unwrap(), bytes);
    }
}
