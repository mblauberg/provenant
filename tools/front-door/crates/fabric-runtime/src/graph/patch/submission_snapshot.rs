use super::*;

/// Validate a supplied sealed submission before the host performs Git effects.
pub fn validate_submission_snapshot(
    document: &GraphDocument,
    limits: &crate::config::GraphLimits,
    worktree_layout: provenant_config::WorktreeLayoutPort,
) -> Result<(), PatchError> {
    let Some(patch) = &document.submission_patch else {
        return Ok(());
    };
    let library = TemplateLibrary::bundled();
    let resolvers = BTreeMap::new();
    let context = PatchContext {
        catalogue: None,
        library: &library,
        resolvers: &resolvers,
        journal: None,
        limits,
        worktree_layout,
    };
    verify_submission_snapshot(document, patch, &context)
}

pub(super) fn verify_submission_snapshot(
    document: &GraphDocument,
    patch: &Patch,
    context: &PatchContext<'_>,
) -> Result<(), PatchError> {
    let mut verifier_patch = patch.clone();
    for node in &mut verifier_patch.nodes {
        strip_template_pr_policy(node);
    }
    let compiled = compile_submission(
        &document.graph_id,
        &verifier_patch,
        context,
        document.integration_branch.as_deref(),
    )?;
    let declarations = context
        .library
        .with(Layer::Project, &document.template_library)
        .map_err(PatchError::invalid)?;
    let mut actual = serde_json::to_value(&compiled.nodes)
        .map_err(|error| PatchError::invalid(error.to_string()))?;
    let expected = serde_json::to_value(&document.nodes)
        .map_err(|error| PatchError::invalid(error.to_string()))?;
    if let Some(nodes) = actual.as_array_mut() {
        for (node, source) in nodes.iter_mut().zip(&verifier_patch.nodes) {
            let inherited = source
                .get("use")
                .and_then(Value::as_str)
                .and_then(|name| declarations.resolve(name).ok())
                .and_then(|template| template.pr_policy);
            super::super::template::apply_pr_policy_default(node, inherited, Some(&declarations));
        }
    }
    if actual != expected {
        return Err(PatchError::invalid("submission differs from bound nodes"));
    }
    Ok(())
}

/// Retain the initial mutation alongside the immutable submitted topology.
/// Host binding has already resolved routes and worktrees. Inline snapshots
/// keep those effective nodes replayable without consulting mutable layers.
pub fn submission(
    document: &mut GraphDocument,
    key: &str,
    limits: &crate::config::GraphLimits,
    worktree_layout: provenant_config::WorktreeLayoutPort,
) -> Result<(), PatchError> {
    *document = prompt_text::normalise(document, prompt_text::Context::Document)
        .map_err(PatchError::invalid)?;
    for node in &mut document.nodes {
        node.template.get_or_insert_with(|| "raw".into());
    }
    let mut patch = Patch {
        schema_version: PATCH_SCHEMA_VERSION,
        expected_revision: Some(0),
        idempotency_key: Some(key.to_owned()),
        reason: Some("initial submission".into()),
        ..Default::default()
    };
    let parameters = document
        .provenance
        .as_ref()
        .map(|provenance| provenance.parameters.clone())
        .unwrap_or_default();
    for (index, node) in document.nodes.iter().enumerate() {
        let mut raw = serde_json::to_value(node).map_err(|e| PatchError::invalid(e.to_string()))?;
        // Snapshot compiled nodes without inheriting template behaviour a
        // second time. A requested sizing plan must not run again after the
        // original brief has already been compiled.
        // Explicit extensions retain their provenance.
        let original = raw.get("template").and_then(Value::as_str).unwrap_or("raw");
        let name = if original == "implement" || original.contains('.') {
            format!("submission-node-{index}")
        } else {
            original.to_owned()
        };
        let mut template = Template::default();
        let mut supplied = Map::new();
        for (name, value) in &parameters {
            use super::super::template::{ParameterKind, TemplateParameter};
            let kind = match value {
                Value::Null => continue,
                Value::Bool(_) => ParameterKind::Boolean,
                Value::Number(number) if number.is_i64() || number.is_u64() => {
                    ParameterKind::Integer
                }
                Value::Number(_) => ParameterKind::Number,
                Value::String(_) => ParameterKind::String,
                Value::Array(_) => ParameterKind::List,
                Value::Object(_) => ParameterKind::Table,
            };
            template.parameters.insert(
                name.clone(),
                TemplateParameter {
                    extra: Default::default(),
                    kind,
                    default: None,
                    min: None,
                    max: None,
                    allowed: Vec::new(),
                    doc: None,
                },
            );
            supplied.insert(name.clone(), value.clone());
        }
        patch.templates.insert(name.clone(), template);
        super::super::template::preserve_compiled_metadata(&mut raw)
            .map_err(PatchError::invalid)?;
        raw["use"] = Value::String(name);
        raw["with"] = Value::Object(supplied);
        patch.nodes.push(raw);
    }
    let library = TemplateLibrary::bundled();
    let resolvers = BTreeMap::new();
    let context = PatchContext {
        catalogue: None,
        library: &library,
        resolvers: &resolvers,
        journal: None,
        limits,
        worktree_layout,
    };
    verify_submission_snapshot(document, &patch, &context)?;
    document.submission_patch = Some(patch);
    super::admit_submission(document, &context)?;
    Ok(())
}

fn strip_template_pr_policy(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            if let Some(Value::Object(attempt)) = fields.get_mut("attempt") {
                attempt.remove("template_pr_policy");
            }
            for child in fields.values_mut() {
                strip_template_pr_policy(child);
            }
        }
        Value::Array(values) => {
            for child in values {
                strip_template_pr_policy(child);
            }
        }
        _ => {}
    }
}
