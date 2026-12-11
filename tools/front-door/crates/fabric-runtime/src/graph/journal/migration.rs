use super::super::wake;
use super::super::{CanonicalV1, Directory, Limits, LockMode, PublishMode, prompt_store};
use super::{
    CHECKPOINT_SCHEMA_VERSION, JournalError, MAX_CHECKPOINT_BYTES, MAX_CHECKPOINT_MEMBERS,
    StoredCheckpoint, checkpoint_digest, checkpoint_file_name, read_checkpoint_bytes,
};
use std::ffi::{OsStr, OsString};

pub(in crate::graph) fn migrate_checkpoint_bytes(bytes: &[u8]) -> Result<Vec<u8>, JournalError> {
    let value: serde_json::Value = provenant_records::decode(
        bytes,
        Limits {
            max_bytes: MAX_CHECKPOINT_BYTES.max(bytes.len() as u64),
            max_depth: 64,
            max_members: MAX_CHECKPOINT_MEMBERS,
        },
    )?;
    let version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64);
    if version == Some(CHECKPOINT_SCHEMA_VERSION) || !matches!(version, Some(2) | Some(3) | Some(4))
    {
        // A current record needs no write, but still uses the shared reader
        // validation. Unsupported versions are named unverified by the store.
        let graph_id = value
            .pointer("/checkpoint/graph_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(JournalError::BadEnvelope)?;
        super::decode_checkpoint_limited(bytes, graph_id, bytes.len() as u64)?.validated_view()?;
        return Ok(bytes.to_vec());
    }
    let mut value = value;
    {
        let checkpoint = value.get("checkpoint").ok_or(JournalError::BadEnvelope)?;
        let execution = value.get("execution").ok_or(JournalError::BadEnvelope)?;
        let digest =
            CanonicalV1::record_digest("fabric-graph-checkpoint", 2, &(checkpoint, execution))?;
        if value.get("digest").and_then(serde_json::Value::as_str)
            != Some(digest.to_string().as_str())
        {
            return Err(JournalError::BadDigest);
        }
    }
    // A sealed plan with a decide node cannot decode once the kind is gone,
    // and its plan digest binds the plan, so it cannot be faithfully rewritten.
    // It keeps its bytes and is named in the cut-over report instead.
    if value
        .pointer("/execution/document")
        .is_some_and(|document| {
            ["/nodes", "/submission_patch/nodes"]
                .iter()
                .any(|key| document.pointer(key).is_some_and(has_decide_node))
        })
        || value
            .pointer("/checkpoint/expansions")
            .is_some_and(expansions_have_decide)
        || [
            "/execution/document/template_library",
            "/execution/document/submission_patch/templates",
        ]
        .iter()
        .any(|key| value.pointer(key).is_some_and(templates_have_decide_kind))
    {
        return Err(JournalError::RetiredNodeKind);
    }
    value = migrate(
        version.ok_or(JournalError::BadEnvelope)?,
        CHECKPOINT_SCHEMA_VERSION,
        value,
    )?;
    let mut stored: StoredCheckpoint =
        serde_json::from_value(value).map_err(|_| JournalError::BadEnvelope)?;
    wake::refresh_wake(&mut stored.checkpoint);
    stored.validated_view()?;
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)?.to_string();
    Ok(CanonicalV1::bytes(&stored)?.as_bytes().to_vec())
}

fn migrate_checkpoint_2_3(mut value: serde_json::Value) -> Result<serde_json::Value, JournalError> {
    fn rename(object: &mut serde_json::Map<String, serde_json::Value>, old: &str, new: &str) {
        if let Some(value) = object.remove(old) {
            object.entry(new.to_owned()).or_insert(value);
        }
    }
    walk_progress_values(
        value
            .get_mut("checkpoint")
            .ok_or(JournalError::BadEnvelope)?,
        &mut |node| {
            rename(node, "advance_error_code", "advance_code");
            rename(node, "advance_error", "advance_note");
            if node.get("advance_code").and_then(serde_json::Value::as_str)
                == Some("writer_declared_stop")
            {
                node.insert("advance_code".into(), "declared_stop".into());
            }
            Ok(())
        },
    )?;
    let execution = value
        .get_mut("execution")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or(JournalError::BadEnvelope)?;
    rename(execution, "advance_error", "advance_note");
    value["schema_version"] = 3.into();
    Ok(value)
}

/// Whether a sealed plan has a decide node, at any nesting depth. Only the
/// document's own nodes are inspected: a template library may still define one.
fn has_decide_node(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            object.get("kind").and_then(serde_json::Value::as_str) == Some("decide")
                || object.get("decide").is_some_and(|decide| !decide.is_null())
                || object.values().any(has_decide_node)
        }
        serde_json::Value::Array(values) => values.iter().any(has_decide_node),
        _ => false,
    }
}

/// Decide nodes can also be admitted by expansion patches, including ones an
/// earlier expansion retired. Only `nodes` arrays hold graph nodes; the rest of
/// an expansion is walked for retired copies.
fn expansions_have_decide(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(values) => values.iter().any(expansions_have_decide),
        serde_json::Value::Object(object) => {
            object.get("nodes").is_some_and(has_decide_node)
                || object.get("expansion").is_some_and(expansions_have_decide)
                || object.get("retired").is_some_and(expansions_have_decide)
        }
        _ => false,
    }
}

/// A template declared with the retired executor kind cannot decode either.
fn templates_have_decide_kind(value: &serde_json::Value) -> bool {
    value.as_object().is_some_and(|templates| {
        templates.values().any(|template| {
            template.get("kind").and_then(serde_json::Value::as_str) == Some("decide")
        })
    })
}

/// Pure transform hook for the batch's next graph-store version. Store cutover
/// calls this while holding the graph store's migration lock, then publishes
/// the returned record atomically.
pub fn migrate(
    from: u64,
    to: u64,
    mut record: serde_json::Value,
) -> Result<serde_json::Value, JournalError> {
    if from == to {
        return Ok(record);
    }
    if from > to {
        return Err(JournalError::BadEnvelope);
    }
    // Keep intermediate records raw: older fields may not decode in current types.
    for step in from..to {
        match step {
            2 => record = migrate_checkpoint_2_3(record)?,
            3 => migrate_3_4(&mut record)?,
            4 => migrate_4_5(&mut record)?,
            _ => return Err(JournalError::BadEnvelope),
        }
        record["schema_version"] = (step + 1).into();
    }
    Ok(record)
}

/// Visit every progress-shaped value under the checkpoint, independent of its
/// location: live nodes, recursive dependency snapshots and retired expansions.
/// Requiring the progress identity/state/attempt fields excludes plan nodes and
/// result projections (whose plain-text warnings must stay plain text).
fn walk_progress_values(
    value: &mut serde_json::Value,
    rewrite: &mut impl FnMut(
        &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), JournalError>,
) -> Result<(), JournalError> {
    match value {
        serde_json::Value::Object(object) => {
            if object.contains_key("id")
                && object.contains_key("state")
                && object.contains_key("attempts")
            {
                rewrite(object)?;
            }
            for value in object.values_mut() {
                walk_progress_values(value, rewrite)?;
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                walk_progress_values(value, rewrite)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn migrate_3_4(record: &mut serde_json::Value) -> Result<(), JournalError> {
    walk_progress_values(
        record
            .get_mut("checkpoint")
            .ok_or(JournalError::BadEnvelope)?,
        &mut |node| {
            if let Some(warnings) = node.get_mut("warnings") {
                for warning in warnings.as_array_mut().ok_or(JournalError::BadEnvelope)? {
                    if let Some(message) = warning.as_str() {
                        *warning = serde_json::json!({
                            "code": "LEGACY_WARNING", "message": message,
                            "source": { "layer": "default" }
                        });
                    }
                }
            }
            Ok(())
        },
    )?;

    fn rewrite_sealed_values(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Array(values) => {
                for value in values {
                    rewrite_sealed_values(value);
                }
            }
            serde_json::Value::Object(object) => {
                if let Some(accepted) = object
                    .get("accept_inconclusive_without_blocking")
                    .and_then(serde_json::Value::as_bool)
                {
                    object.remove("accept_inconclusive_without_blocking");
                    object.insert(
                        "accept_below".into(),
                        serde_json::Value::String(if accepted { "blocking" } else { "off" }.into()),
                    );
                }
                if let Some(isolation) = object.remove("lanes.isolation") {
                    if isolation.as_str() == Some("shared") {
                        object.insert(
                            "lanes.read_source".into(),
                            provenant_config::READ_SOURCE_LIVE.into(),
                        );
                    } else if isolation.as_str() != Some("private") {
                        object.insert("lanes.isolation".into(), isolation);
                    }
                }
                for (key, value) in object.iter_mut() {
                    // The run and fabric stores renamed this cause in their
                    // own SQL steps; a graph outcome or cause carries it too.
                    if (key == "preparation_refused" || key == "cause" || key.ends_with("_cause"))
                        && value.as_str() == Some("handoff_refused")
                    {
                        *value = serde_json::Value::String("launch_handoff_refused".into());
                        continue;
                    }
                    if (key == "source" || key.ends_with("_source"))
                        && let Some(source) = value.as_str()
                    {
                        let replacement = match source {
                            "shipped_default" | "bundled" | "builtin" => Some("default"),
                            "dispatch" => Some("launch"),
                            _ => None,
                        };
                        if let Some(replacement) = replacement {
                            *value = serde_json::Value::String(replacement.into());
                            continue;
                        }
                    }
                    rewrite_sealed_values(value);
                }
            }
            _ => {}
        }
    }
    // Sealed settings and persisted source tags live in both the checkpoint
    // and the execution side of the envelope, so rewrite the whole record.
    rewrite_sealed_values(record);
    Ok(())
}

/// The retired `loop_ask_closed` cause is now the ordinary paused cause, in
/// both its typed object form and a bare code string.
fn rename_loop_ask_closed(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) if text == "loop_ask_closed" => {
            *text = "loop_paused".into();
        }
        serde_json::Value::Object(object)
            if object.get("kind").and_then(serde_json::Value::as_str)
                == Some("loop_ask_closed") =>
        {
            object.insert("kind".into(), "loop_paused".into());
        }
        _ => {}
    }
}

/// Version 5 retires human asks from graphs. A checkpoint keeps its node
/// progress; the inbox links, the ask identity and the park's request receipt
/// are dropped, and the loop/land/queue records that named them are rewritten
/// in place. The sealed plan is left as it is: a retired field becomes an
/// ignored extra field, so the plan digest still verifies.
fn migrate_4_5(record: &mut serde_json::Value) -> Result<(), JournalError> {
    /// Rewrite one node progress record: drop the ask-owned fields, rewrite
    /// the retired loop cause and land policy, and keep everything else.
    fn migrate_progress(
        node: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), JournalError> {
        node.remove("owner_notified");
        if let Some(park) = node
            .get_mut("delivery_park")
            .and_then(serde_json::Value::as_object_mut)
        {
            park.remove("request_id");
            park.remove("operation_id");
        }
        if node.get("state").and_then(serde_json::Value::as_str) == Some("running")
            && node
                .get("delivery_park")
                .and_then(|park| park.get("reason"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|reason| reason != "ci_unavailable")
        {
            node.insert("state".into(), "blocked".into());
        }
        for field in ["loop_cause", "loop_pause_code"] {
            if let Some(value) = node.get_mut(field) {
                rename_loop_ask_closed(value);
            }
        }
        if let Some(land) = node
            .get_mut("land")
            .and_then(serde_json::Value::as_object_mut)
        {
            if land.get("policy").and_then(serde_json::Value::as_str) == Some("ask") {
                land.insert("policy".into(), "chair".into());
            }
            if let Some(chair) = land
                .get_mut("authorised_by")
                .and_then(serde_json::Value::as_object_mut)
                .filter(|authority| {
                    authority.get("type").and_then(serde_json::Value::as_str) == Some("chair")
                })
            {
                chair.remove("ask_id");
            }
        }
        Ok(())
    }

    // Expansions also retain dispositions outside their progress copies.
    fn migrate_dispositions(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(disposition) = object
                    .get_mut("delivery_review_disposition")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    disposition.remove("request_id");
                    disposition.remove("answer_id");
                }
                for value in object.values_mut() {
                    migrate_dispositions(value);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    migrate_dispositions(value);
                }
            }
            _ => {}
        }
    }
    let checkpoint = record
        .get_mut("checkpoint")
        .ok_or(JournalError::BadEnvelope)?;
    walk_progress_values(checkpoint, &mut migrate_progress)?;
    migrate_dispositions(checkpoint);
    let checkpoint = record
        .get_mut("checkpoint")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or(JournalError::BadEnvelope)?;
    for field in ["asks", "ask_actor", "pause_asks"] {
        checkpoint.remove(field);
    }
    if let Some(pause) = checkpoint
        .get_mut("pause")
        .and_then(serde_json::Value::as_object_mut)
        && pause.get("kind").and_then(serde_json::Value::as_str) == Some("loop_ask_closed")
    {
        pause.insert("kind".into(), "loop_paused".into());
    }
    if let Some(intents) = checkpoint
        .get_mut("delivery_queue_controls")
        .and_then(|controls| controls.get_mut("intents"))
        .and_then(serde_json::Value::as_object_mut)
    {
        for intent in intents.values_mut() {
            let intent = intent.as_object_mut().ok_or(JournalError::BadEnvelope)?;
            intent.remove("request_id");
            intent.remove("answer_id");
            if intent.get("phase").and_then(serde_json::Value::as_str) == Some("answered") {
                intent.insert("phase".into(), "pending".into());
            }
        }
    }
    Ok(())
}

/// What a graph-store cut-over did: the checkpoints it rewrote, and the ones it
/// left in place because their contents could not be migrated or validated.
#[derive(Debug, Default)]
pub struct StoreMigration {
    pub changed: Vec<String>,
    pub unverified: Vec<String>,
    pub unverified_codes: std::collections::BTreeMap<String, String>,
}

impl StoreMigration {
    fn record_unverified(&mut self, graph: String, error: &JournalError) {
        self.unverified_codes
            .insert(graph.clone(), error.code().to_owned());
        self.unverified.push(graph);
    }
}

/// Content errors belong to one graph. Only store access/durability errors
/// abort the cut-over, leaving the migration marker for the next pass.
fn store_failure(error: &JournalError) -> bool {
    matches!(
        error.root_cause(),
        JournalError::Io(_) | JournalError::Filesystem(_) | JournalError::DurabilityUnconfirmed(_)
    )
}

/// One cut-over for the graph store. Each checkpoint is transformed under its
/// own journal lock. The marker makes an interrupted pass resumable, and a
/// record already at `to` is skipped without a write. A graph that cannot be
/// migrated or validated keeps its bytes and is named with its error code in
/// `unverified_codes`. Only I/O, locking and durability failures abort the pass.
pub fn migrate_store(state_root: &std::path::Path) -> Result<StoreMigration, JournalError> {
    let graphs = state_root.join("fabric").join("graphs");
    let mut changed = StoreMigration::default();
    let entries = match std::fs::read_dir(&graphs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(changed),
        Err(error) => return Err(error.into()),
    };
    let marker = graphs.join(format!("migrating-{CHECKPOINT_SCHEMA_VERSION}"));
    let mut prepared = Vec::new();
    for project in entries {
        let project = project?;
        if !project.file_type()?.is_dir() {
            continue;
        }
        let Some(project_name) = project.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let directory = Directory::open_anchor(&project.path())?;
        let names: Vec<OsString> = directory.entries()?.collect::<Result<Vec<_>, _>>()?;
        for name in names {
            let Some(text) = name.to_str() else {
                continue;
            };
            let Some(id) = text
                .strip_prefix("graph-")
                .and_then(|rest| rest.strip_suffix(".json"))
            else {
                continue;
            };
            let lock_name = format!("graph-{id}.lock");
            let guard = directory.try_lock(OsStr::new(&lock_name), LockMode::Exclusive)?;
            let migration = (|| {
                let Some(bytes) = read_checkpoint_bytes(&directory, id)? else {
                    return Ok(None);
                };
                let inline = prompt_store::rehydrate(&directory, id, &bytes)?.into_owned();
                let migrated = migrate_checkpoint_bytes(&inline)?;
                Ok(Some((inline, migrated)))
            })();
            let (inline, migrated) = match migration {
                Ok(Some(pair)) => pair,
                Ok(None) => continue,
                Err(error) if !store_failure(&error) => {
                    changed.record_unverified(format!("{project_name}/{text}"), &error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            if migrated.as_slice() != &*inline {
                prepared.push((
                    project.path(),
                    project_name.clone(),
                    text.to_owned(),
                    id.to_owned(),
                    guard,
                    migrated,
                ));
            }
        }
    }
    std::fs::write(&marker, b"")?;
    let result = (|| -> Result<(), JournalError> {
        for (path, project_name, text, id, _guard, migrated) in prepared {
            let directory = Directory::open_anchor(&path)?;
            let compact = (|| {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&migrated).map_err(|_| JournalError::BadEnvelope)?;
                prompt_store::externalise(&directory, &id, &mut value)?;
                let compact = CanonicalV1::bytes(&value)?;
                if compact.as_bytes().len() as u64 > MAX_CHECKPOINT_BYTES {
                    return Err(JournalError::TooLarge);
                }
                Ok(compact)
            })();
            let compact = match compact {
                Ok(compact) => compact,
                Err(error) if !store_failure(&error) => {
                    changed.record_unverified(format!("{project_name}/{text}"), &error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            directory
                .atomic_write(
                    &checkpoint_file_name(&id),
                    ".graph-migrate.",
                    compact.as_bytes(),
                    PublishMode::Replace,
                )?
                .require_durable()
                .map_err(JournalError::DurabilityUnconfirmed)?;
            changed.changed.push(format!("{project_name}/{text}"));
        }
        Ok(())
    })();
    result?;
    std::fs::remove_file(&marker)?;
    Ok(changed)
}
