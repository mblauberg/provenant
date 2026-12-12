use super::super::wake;
use super::super::{CanonicalV1, Directory, Limits, LockMode, PublishMode, prompt_store};
use super::{
    CHECKPOINT_SCHEMA_VERSION, JournalError, MAX_CHECKPOINT_BYTES, MAX_CHECKPOINT_MEMBERS,
    StoredCheckpoint, checkpoint_digest, checkpoint_file_name, read_checkpoint_bytes,
};
use super::{
    GraphCheckpoint, GraphError, plan_digest, plans, replay_limits, validate_flat_plan,
    validate_replay_plan, validated_checkpoint_view,
};
use provenant_os::fs::FileKind;
use std::ffi::{OsStr, OsString};

impl StoredCheckpoint {
    /// Cut-over validates the same prepared view as runtime advancement.
    /// It never changes the stored cancellation representation.
    pub(in crate::graph) fn validated_view(&self) -> Result<GraphCheckpoint, JournalError> {
        let document = &self.execution.document;
        let limits = replay_limits();
        let (base, _) =
            validate_replay_plan(document, &limits).map_err(|_| JournalError::InvalidTopology)?;
        let digest = plan_digest(&base)?.to_string();
        plans::validate_persisted_topology(
            document,
            &self.checkpoint.extensions,
            &self.checkpoint.expansions,
            &limits,
        )
        .map_err(|_| JournalError::InvalidTopology)?;
        let expanded = plans::expand(
            document,
            &self.checkpoint.extensions,
            &self.checkpoint.expansions,
            &limits,
        )
        .map_err(|_| JournalError::InvalidTopology)?;
        let (plan, _) =
            validate_flat_plan(&expanded, &limits).map_err(|_| JournalError::InvalidTopology)?;
        validated_checkpoint_view::<std::convert::Infallible, JournalError>(
            document,
            &self.checkpoint,
            self.execution.bases,
            &plan,
            &digest,
        )
        .map_err(|error| match error {
            GraphError::PlanChanged => JournalError::BadDigest,
            _ => JournalError::BadEnvelope,
        })
    }
}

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

/// A rewrite applied to one schema-located raw record.
type Rewrite<'a> =
    &'a mut dyn FnMut(&mut serde_json::Map<String, serde_json::Value>) -> Result<(), JournalError>;

/// Visit every node progress record at its schema location: live nodes,
/// their settled dependency snapshots and retired expansions' progress, each
/// recursively. Flattened extra fields and output payloads stay opaque, so a
/// retained value that merely looks like progress is never rewritten.
fn walk_progress_values(
    checkpoint: &mut serde_json::Value,
    rewrite: Rewrite<'_>,
) -> Result<(), JournalError> {
    fn progress(value: &mut serde_json::Value, rewrite: Rewrite<'_>) -> Result<(), JournalError> {
        let node = value.as_object_mut().ok_or(JournalError::BadEnvelope)?;
        rewrite(node)?;
        if let Some(snapshots) = node.get_mut("settled_dependency_snapshots") {
            for snapshot in snapshots
                .as_object_mut()
                .ok_or(JournalError::BadEnvelope)?
                .values_mut()
            {
                progress(snapshot, rewrite)?;
            }
        }
        Ok(())
    }
    for node in located_array(checkpoint, "nodes")? {
        progress(node, rewrite)?;
    }
    walk_expansions(checkpoint, &mut |expansion| {
        if let Some(retired) = expansion
            .get_mut("retired")
            .filter(|value| !value.is_null())
        {
            for node in located_array(retired, "progress")? {
                progress(node, rewrite)?;
            }
        }
        Ok(())
    })
}

/// Visit every expansion record: the checkpoint's own and each retired
/// expansion it replaced, recursively.
fn walk_expansions(
    checkpoint: &mut serde_json::Value,
    rewrite: Rewrite<'_>,
) -> Result<(), JournalError> {
    fn expansion(value: &mut serde_json::Value, rewrite: Rewrite<'_>) -> Result<(), JournalError> {
        let record = value.as_object_mut().ok_or(JournalError::BadEnvelope)?;
        rewrite(record)?;
        if let Some(inner) = record
            .get_mut("retired")
            .filter(|value| !value.is_null())
            .and_then(|retired| retired.get_mut("expansion"))
        {
            expansion(inner, rewrite)?;
        }
        Ok(())
    }
    for record in located_array(checkpoint, "expansions")? {
        expansion(record, rewrite)?;
    }
    Ok(())
}

/// A schema-owned array field; absent means empty, any other shape is corrupt.
fn located_array<'a>(
    value: &'a mut serde_json::Value,
    field: &str,
) -> Result<std::slice::IterMut<'a, serde_json::Value>, JournalError> {
    match value.get_mut(field) {
        None => Ok([].iter_mut()),
        Some(items) => Ok(items
            .as_array_mut()
            .ok_or(JournalError::BadEnvelope)?
            .iter_mut()),
    }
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

    /// Progress and expansion records each carry a disposition; its ask
    /// receipt ids are retired.
    fn strip_disposition(record: &mut serde_json::Map<String, serde_json::Value>) {
        if let Some(disposition) = record
            .get_mut("delivery_review_disposition")
            .and_then(serde_json::Value::as_object_mut)
        {
            disposition.remove("request_id");
            disposition.remove("answer_id");
        }
    }
    let checkpoint = record
        .get_mut("checkpoint")
        .ok_or(JournalError::BadEnvelope)?;
    walk_progress_values(checkpoint, &mut |node| {
        strip_disposition(node);
        migrate_progress(node)
    })?;
    walk_expansions(checkpoint, &mut |expansion| {
        strip_disposition(expansion);
        Ok(())
    })?;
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

/// The install receipt id of the graph-store cut-over. It names the schema
/// version it migrates to, so each checkpoint version bump runs its cut-over
/// once instead of matching the receipt of an earlier one.
/// A test pins that it ends with the current version.
pub const GRAPH_STORE_CUTOVER_ID: &str = "graph-store-cutover-v5";

/// An older checkpoint read by a reader is migrated in memory through the
/// same transform the cut-over persists, so no reader depends on the cut-over
/// having run. Current bytes pass through unparsed beyond their version.
pub(super) fn upgrade_on_read(bytes: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>, JournalError> {
    if needs_upgrade(bytes) {
        Ok(std::borrow::Cow::Owned(migrate_checkpoint_bytes(bytes)?))
    } else {
        Ok(std::borrow::Cow::Borrowed(bytes))
    }
}

/// True when stored bytes carry an older checkpoint version the cut-over
/// transform upgrades. A save publishes such a record even when its logical
/// contents are unchanged, so the store converges on the current form.
pub(super) fn needs_upgrade(bytes: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Version {
        schema_version: Option<u64>,
    }
    serde_json::from_slice::<Version>(bytes)
        .ok()
        .and_then(|version| version.schema_version)
        .is_some_and(|version| (2..CHECKPOINT_SCHEMA_VERSION).contains(&version))
}

/// One cut-over for the graph store. Each checkpoint is migrated and written
/// under its own journal lock, which is released before the next graph, so a
/// live store needs no quiescence and no pass holds more than one lock. A
/// graph whose lock is busy, or that cannot be migrated or validated, keeps
/// its bytes and is named with its error code in `unverified_codes`; readers
/// still migrate it in memory, and its next save persists the current form.
/// The marker makes an interrupted pass resumable. Only I/O and durability
/// failures abort the pass.
pub fn migrate_store(state_root: &std::path::Path) -> Result<StoreMigration, JournalError> {
    let graphs = state_root.join("fabric").join("graphs");
    let mut changed = StoreMigration::default();
    let entries = match std::fs::read_dir(&graphs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(changed),
        Err(error) => return Err(error.into()),
    };
    let graph_directory = Directory::open_anchor(&graphs)?;
    let marker = format!("migrating-{CHECKPOINT_SCHEMA_VERSION}");
    graph_directory
        .atomic_write(
            OsStr::new(&marker),
            ".migrating-",
            b"",
            PublishMode::Replace,
        )?
        .require_durable()
        .map_err(JournalError::DurabilityUnconfirmed)?;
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
            let graph = format!("{project_name}/{text}");
            match migrate_one(&directory, id) {
                Ok(true) => changed.changed.push(graph),
                Ok(false) => {}
                Err(error) if !store_failure(&error) || error.is_lock_timeout() => {
                    changed.record_unverified(graph, &error);
                }
                Err(error) => return Err(error),
            }
        }
    }
    graph_directory.unlink(OsStr::new(&marker))?;
    graph_directory.sync()?;
    Ok(changed)
}

/// Exercise candidate checkpoint migrations against stored bytes without
/// publishing them. Content that the cut-over would report as unverified stays
/// unverified; store access failures still refuse the candidate.
pub fn preflight_store(state_root: &std::path::Path) -> Result<(), JournalError> {
    let graphs = state_root.join("fabric").join("graphs");
    let projects = match std::fs::read_dir(&graphs) {
        Ok(projects) => projects,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let graph_directory = Directory::open_anchor(&graphs)?;
    let marker = format!("migrating-{CHECKPOINT_SCHEMA_VERSION}");
    match graph_directory.metadata_at(OsStr::new(&marker), false) {
        Ok(metadata) if metadata.kind == FileKind::Regular => {}
        Ok(_) => {
            return Err(JournalError::Io(std::io::Error::other(format!(
                "{marker} is not a regular migration marker"
            ))));
        }
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(error.into()),
    }
    graph_directory.probe_writable()?;
    for project in projects {
        let project = project?;
        if !project.file_type()?.is_dir() {
            continue;
        }
        let directory = Directory::open_anchor(&project.path())?;
        let mut needs_write = false;
        let mut needs_lock_create = false;
        for name in directory.entries()? {
            let name = name?;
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
            needs_lock_create |= !directory.probe_lock_openable(OsStr::new(&lock_name))?;
            match preflight_one(&directory, id) {
                Ok(changed) => needs_write |= changed,
                Err(error) if !store_failure(&error) => {}
                Err(error) => return Err(error),
            }
        }
        if needs_write || needs_lock_create {
            directory.probe_writable()?;
        }
    }
    Ok(())
}

fn preflight_one(directory: &Directory, id: &str) -> Result<bool, JournalError> {
    let Some(bytes) = read_checkpoint_bytes(directory, id)? else {
        return Ok(false);
    };
    let inline = prompt_store::rehydrate(directory, id, &bytes)?;
    let migrated = migrate_checkpoint_bytes(&inline)?;
    Ok(migrated.as_slice() != inline.as_ref())
}

/// Migrate one checkpoint under its journal lock; true when it was rewritten.
fn migrate_one(directory: &Directory, id: &str) -> Result<bool, JournalError> {
    let lock_name = format!("graph-{id}.lock");
    let _guard = directory.try_lock(OsStr::new(&lock_name), LockMode::Exclusive)?;
    let Some(bytes) = read_checkpoint_bytes(directory, id)? else {
        return Ok(false);
    };
    let inline = prompt_store::rehydrate(directory, id, &bytes)?.into_owned();
    let migrated = migrate_checkpoint_bytes(&inline)?;
    if migrated.as_slice() == inline.as_slice() {
        return Ok(false);
    }
    let mut value: serde_json::Value =
        serde_json::from_slice(&migrated).map_err(|_| JournalError::BadEnvelope)?;
    prompt_store::externalise(directory, id, &mut value)?;
    let compact = CanonicalV1::bytes(&value)?;
    if compact.as_bytes().len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(JournalError::TooLarge);
    }
    directory
        .atomic_write(
            &checkpoint_file_name(id),
            ".graph-migrate.",
            compact.as_bytes(),
            PublishMode::Replace,
        )?
        .require_durable()
        .map_err(JournalError::DurabilityUnconfirmed)?;
    Ok(true)
}
