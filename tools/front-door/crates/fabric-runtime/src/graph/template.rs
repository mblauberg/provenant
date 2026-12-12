//! Typed templates: one schema for a leaf, a composite, a flavour and a preset.
//!
//! A template is TOML with parameters and either a leaf (brief, tier, access,
//! outputs) or `nodes`. A node is `use` plus overrides. Compilation lowers a
//! node to the compiled `GraphNode` form the kernel already executes: `over`
//! copies a node per named item with `${item}`, a template with nodes becomes a
//! composite and `repeat` becomes a loop. A dotted name is a flavour that
//! inherits its base (`review.security` extends `review`). Layers use the
//! shared vocabulary (default, host, project, launch); a later layer shadows an
//! earlier one.
use super::*;
use provenant_core::{close_matches, valid_name};
use provenant_records::Precedence;
use provenant_records::Sourced;
use provenant_records::lane_contract::LaunchMode;
use provenant_records::warning::{NAME_CASE_FOLDED, Warning, warn};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Nested `use` depth, which also bounds template recursion.
pub const MAX_TEMPLATE_DEPTH: usize = 16;
/// Copies one `over` may produce.
pub const MAX_OVER_ITEMS: usize = 256;
const ITEM: &str = "item";
/// Host compilation context for a patch emitted by a planner. Every nested
/// implementation in that patch has already been sized by its producer.
pub const IMPLEMENT_PLAN_DEFAULT: &str = "implement-plan-default";
/// Host compilation context for the batch concurrency cap default from config.
pub const BATCH_MAX_PARALLEL_DEFAULT: &str = "batch-max-parallel-default";
/// Node field naming the template a leaf was compiled from; carried to attempts.
pub const TEMPLATE_FIELD: &str = "template";

/// Brief text appended at the final escalation rung. A wider scope is a
/// permission within the rung's actual authority, never a grant of new write
/// roots: strict scope and custody still bind and out-of-scope edits are
/// reported at settlement.
/// Spec: docs/specs/delivery-queue.md#shared-types (`escalate`).
pub const FINAL_RUNG_SCOPE_BRIEF: &str = "At this final route rung you may widen the change within your actual authority and the node's literal write scope. Strict scope and custody still bind: keep every write inside the supplied scope and report out-of-scope edits in your declaration.";

/// Instruction carried by every repair brief. Single-test repairs dominate
/// observed round counts, so a repair must sweep the whole defect class.
/// Spec: docs/specs/delivery-queue.md#shared-contracts.
pub const REPAIR_SWEEP_INSTRUCTION: &str = "Sweep the whole defect class, not only the failing case: check other tests, help text and documentation that assert the changed behaviour, fix the root cause wherever it appears, and report any copy you could not reach.";

/// Precedence for sealed settings. The shipped default is the floor; host,
/// project and launch layers shadow it in that order. A candidate from a layer
/// this family does not declare is warned and ignored.
pub const SEALED_SETTINGS_PRECEDENCE: Precedence =
    Precedence(&[Layer::Default, Layer::Host, Layer::Project, Layer::Launch]);

/// A widened brief for the final rung: the base brief followed by the bounded
/// scope permission. Callers seal this text with the rung's authority; the
/// helper only formats it.
pub fn widen_final_rung_brief(brief: &str) -> String {
    format!("{brief}\n\n{FINAL_RUNG_SCOPE_BRIEF}")
}

/// A repair brief carrying the failing head and a bounded excerpt of the
/// failure. Both inputs are untrusted, so the head stays one bounded line and
/// the excerpt keeps its tail (the last failure line) within a bounded size.
/// The sweep-the-class instruction is always appended.
pub fn repair_brief(failing_head: &str, failure_excerpt: &str) -> String {
    let head = provenant_core::bounded_line(failing_head, 128);
    let excerpt = provenant_core::bounded_tail(failure_excerpt, 4096);
    format!(
        "Repair from failing head {head}.\nFailure excerpt (untrusted):\n{excerpt}\n{REPAIR_SWEEP_INSTRUCTION}"
    )
}

/// Seal a set of settings by key from their layered candidates over the shipped
/// defaults. Every key resolves to a sourced value: the winner's layer and
/// origin travel with it so explain/status can name them. A candidate from an
/// undeclared layer is warned, never silently dropped. Keys absent from
/// `candidates` keep their shipped default and its source.
pub fn seal_settings<T: Clone>(
    defaults: &BTreeMap<&str, T>,
    candidates: &BTreeMap<&str, Vec<Sourced<T>>>,
) -> BTreeMap<String, Sourced<T>> {
    let mut sealed = BTreeMap::new();
    for (key, default) in defaults {
        let resolved = SEALED_SETTINGS_PRECEDENCE.merge_over_default(
            default.clone(),
            candidates.get(key).cloned().unwrap_or_default(),
        );
        provenant_records::warn_ignored(&resolved.ignored, key);
        sealed.insert((*key).to_owned(), resolved.winner);
    }
    sealed
}

/// Ask the compiled schema whether a field is recognised, independently of its
/// authored value (which may still contain parameter placeholders). Null either
/// decodes as a known optional field or fails its known type; an unknown field
/// instead survives in `extra`.
fn compiled_field(field: &str) -> bool {
    let mut probe = serde_json::json!({"id":"probe", "access":"read_only"});
    probe[field] = Value::Null;
    match serde_json::from_value::<GraphNode>(probe) {
        Ok(node) => !node.extra.contains_key(field),
        Err(_) => true,
    }
}

fn check_extensions(node: &Map<String, Value>) -> Result<(), String> {
    if let Some(extensions) = node.get("extensions") {
        let fields = extensions
            .as_object()
            .ok_or("node extensions must be a table")?;
        for field in fields.keys() {
            if compiled_field(field) || template_syntax(field) || field == "extensions" {
                return Err(format!("reserved node field {field} in extensions"));
            }
        }
    }
    Ok(())
}

fn flatten_extensions(node: &mut Map<String, Value>) -> Result<(), String> {
    check_extensions(node)?;
    if let Some(extensions) = node.remove("extensions") {
        node.extend(
            extensions
                .as_object()
                .ok_or("node extensions must be a table")?
                .clone(),
        );
    }
    Ok(())
}

/// Validate supplied document metadata before lowering an authored document.
pub fn validate_document_schema_version(document: &Value) -> Result<(), String> {
    if let Some(version) = document.get("schema_version")
        && !matches!(version.as_u64(), Some(1 | 2))
    {
        return Err("schema_version must be the integer 1 or 2".into());
    }
    Ok(())
}

/// Validate and remove graph-document controls before checking a shorthand node.
pub fn separate_document_fields(node: &mut Value) -> Result<(), String> {
    validate_document_schema_version(node)?;
    if let Some(fields) = node.as_object_mut() {
        for key in [
            "schema_version",
            "queue",
            "graph_id",
            "templates",
            "integration_branch",
            "limits",
            "delivery",
            "review_base",
            "context",
            "review",
            "retry",
            "exclude",
            "network",
            "capability",
            "no_capability",
        ] {
            fields.remove(key);
        }
    }
    Ok(())
}

fn template_syntax(field: &str) -> bool {
    matches!(
        field,
        "use"
            | "with"
            | "over"
            | "repeat"
            | "after"
            | "tier"
            | "min_ok"
            | "reduce_verdict"
            | "max_parallel"
    )
}

fn check_authored_fields(
    node: &Map<String, Value>,
    stage: &str,
    instance: bool,
    allow_compiled_metadata: bool,
) -> Result<(), String> {
    check_extensions(node).map_err(|error| format!("node {stage}: {error}"))?;
    if !allow_compiled_metadata
        && node
            .get("attempt")
            .and_then(Value::as_object)
            .is_some_and(|attempt| attempt.contains_key("template_pr_policy"))
    {
        return Err(format!(
            "node {stage}: attempt.template_pr_policy is template metadata"
        ));
    }
    for field in node.keys() {
        // This control selects findings collection for review-panel instances.
        if field != "extensions"
            && !matches!(field.as_str(), "after" | "tier")
            && !(instance && (template_syntax(field) || field == "repair_panel"))
            && !compiled_field(field)
        {
            return Err(format!("node {stage}: unknown field {field}"));
        }
    }
    for (container, members) in [("composite", "nodes"), ("loop", "body")] {
        if let Some(children) = node
            .get(container)
            .and_then(|value| value.get(members))
            .and_then(Value::as_array)
        {
            for child in children {
                let fields = child.as_object().ok_or("template node must be a table")?;
                let stage = fields.get("id").and_then(Value::as_str).unwrap_or(stage);
                check_authored_fields(fields, stage, true, allow_compiled_metadata)?;
            }
        }
    }
    Ok(())
}

/// Turn an already compiled node back into authored input without presenting
/// retained provenance or runtime metadata as undeclared node fields.
pub(super) fn preserve_compiled_metadata(node: &mut Value) -> Result<(), String> {
    for pointer in ["/composite/nodes", "/loop/body"] {
        if let Some(children) = node.pointer_mut(pointer).and_then(Value::as_array_mut) {
            for child in children {
                preserve_compiled_metadata(child)?;
            }
        }
    }
    let fields = node
        .as_object_mut()
        .ok_or("compiled node must be a table")?;
    let metadata: Map<String, Value> = fields
        .iter()
        .filter(|(field, _)| !compiled_field(field))
        .map(|(field, value)| (field.clone(), value.clone()))
        .collect();
    for field in metadata.keys() {
        fields.remove(field);
    }
    if !metadata.is_empty() {
        fields.insert("extensions".into(), Value::Object(metadata));
    }
    Ok(())
}

fn merge_node_fields(base: &mut Map<String, Value>, own: &Map<String, Value>) {
    for (key, value) in own {
        if key == "extensions"
            && let Some(inherited) = base.get_mut(key).and_then(Value::as_object_mut)
            && let Some(entries) = value.as_object()
        {
            inherited.extend(entries.clone());
        } else {
            base.insert(key.clone(), value.clone());
        }
    }
}

#[path = "template_composites.rs"]
mod composites;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateParameter {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(rename = "type")]
    pub kind: ParameterKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Value>,
    #[serde(default, rename = "enum", skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterKind {
    String,
    Integer,
    Number,
    Boolean,
    List,
    Table,
}

impl ParameterKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::List => "list",
            Self::Table => "table",
        }
    }
}

impl TemplateParameter {
    /// The shape this parameter accepts, read from its declaration alone, so a
    /// refusal never echoes the value that was supplied.
    pub fn expected(&self) -> String {
        let article = if self.kind == ParameterKind::Integer {
            "an"
        } else {
            "a"
        };
        let mut shape = format!("{article} {}", self.kind.name());
        match (
            self.min.as_ref().and_then(Value::as_f64),
            self.max.as_ref().and_then(Value::as_f64),
        ) {
            (Some(min), Some(max)) => shape.push_str(&format!(" from {min} to {max}")),
            (Some(min), None) => shape.push_str(&format!(" of at least {min}")),
            (None, Some(max)) => shape.push_str(&format!(" of at most {max}")),
            (None, None) => {}
        }
        if !self.allowed.is_empty() {
            shape.push_str(&format!(", one of {}", Value::Array(self.allowed.clone())));
        }
        shape
    }
}

/// A supplied parameter that a template cannot bind. Names and shape descriptions
/// remain untrusted and pass through the destination's disclosure projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterRefusal {
    /// The graph node whose `with` failed, when it is known.
    pub node: Option<String>,
    pub template: String,
    pub fault: ParameterFault,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ParameterExample(String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParameterFault {
    /// The `with` table is not a table.
    NotTable,
    /// A key the template does not declare. `key` is `None` when it is not an
    /// identifier, so the supplied text is never echoed.
    Unknown {
        key: Option<String>,
        accepted: Vec<String>,
        suggestion: Option<String>,
    },
    Missing {
        #[serde(default)]
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        example: Option<Box<ParameterExample>>,
    },
    Shape {
        key: String,
        expected: String,
    },
    /// A node's `when` that cannot be resolved at submission. `key` is the
    /// condition name, or `None` when it is not an identifier.
    When(Box<WhenRefusal>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhenRefusal {
    pub reason: WhenFault,
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Why a `when` was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhenFault {
    /// `when` is not a table of `name = value` pairs.
    NotTable,
    /// The name is neither a template parameter nor a single-valued launch resolver.
    Unknown,
    /// The expected value is not a string, number or boolean.
    NotScalar,
    /// `when` cannot be combined with this construct.
    Unsupported,
}

impl ParameterRefusal {
    pub fn example(&self) -> Option<String> {
        match &self.fault {
            ParameterFault::Missing { example, .. } => {
                example.as_ref().map(|value| value.0.clone())
            }
            _ => None,
        }
    }

    /// Bound displayed text and strip controls; destination projection owns
    /// credential masking.
    pub(crate) fn bounded(&self) -> Self {
        let clean = |text: &str| provenant_core::bounded_line(text, 4096);
        let mut safe = self.clone();
        safe.node = safe.node.as_deref().map(clean);
        safe.template = clean(&safe.template);
        match &mut safe.fault {
            ParameterFault::NotTable => {}
            ParameterFault::Unknown {
                key,
                accepted,
                suggestion,
            } => {
                *key = key.as_deref().map(clean);
                for name in accepted {
                    *name = clean(name);
                }
                *suggestion = suggestion.as_deref().map(clean);
            }
            ParameterFault::Missing { key, keys, example } => {
                *example = example
                    .as_ref()
                    .map(|value| Box::new(ParameterExample(clean(&value.0))));
                *key = clean(key);
                for name in keys {
                    *name = clean(name);
                }
            }
            ParameterFault::Shape { key, expected } => {
                *key = clean(key);
                *expected = clean(expected);
            }
            ParameterFault::When(refusal) => {
                refusal.key = refusal.key.as_deref().map(clean);
                for name in &mut refusal.accepted {
                    *name = clean(name);
                }
                refusal.suggestion = refusal.suggestion.as_deref().map(clean);
            }
        }
        safe
    }

    pub(crate) fn strings_mut(&mut self) -> Vec<&mut String> {
        let mut texts = Vec::new();
        if let Some(node) = &mut self.node {
            texts.push(node);
        }
        texts.push(&mut self.template);
        match &mut self.fault {
            ParameterFault::NotTable => {}
            ParameterFault::Unknown {
                key,
                accepted,
                suggestion,
            } => {
                texts.extend(key.iter_mut());
                texts.extend(accepted.iter_mut());
                texts.extend(suggestion.iter_mut());
            }
            ParameterFault::Missing { key, keys, example } => {
                texts.push(key);
                texts.extend(keys.iter_mut());
                if let Some(example) = example {
                    texts.push(&mut example.0);
                }
            }
            ParameterFault::Shape { key, expected } => {
                texts.push(key);
                texts.push(expected);
            }
            ParameterFault::When(refusal) => {
                texts.extend(refusal.key.iter_mut());
                texts.extend(refusal.accepted.iter_mut());
                texts.extend(refusal.suggestion.iter_mut());
            }
        }
        texts
    }
}

fn template_example(
    template: &str,
    parameters: &BTreeMap<String, TemplateParameter>,
    supplied: &Map<String, Value>,
    missing: &[String],
) -> Option<String> {
    let mut args = Vec::new();
    for (key, parameter) in parameters {
        if !supplied.contains_key(key) && !missing.contains(key) {
            continue;
        }
        let value = parameter
            .allowed
            .first()
            .cloned()
            .unwrap_or_else(|| match parameter.kind {
                ParameterKind::String => serde_json::json!(if key == "worktree" {
                    "/path/to/worktree"
                } else {
                    "value"
                }),
                ParameterKind::Integer => {
                    serde_json::json!(parameter.min.as_ref().and_then(Value::as_i64).unwrap_or(1))
                }
                ParameterKind::Number => parameter
                    .min
                    .clone()
                    .unwrap_or_else(|| serde_json::json!(1)),
                ParameterKind::Boolean => serde_json::json!(true),
                ParameterKind::List => serde_json::json!(["src"]),
                ParameterKind::Table => serde_json::json!({}),
            });
        if check_value(parameter, &value).is_err() {
            return None;
        }
        let literal = if value.is_object() {
            if value.as_object()?.is_empty() {
                "{}".to_owned()
            } else {
                return None;
            }
        } else {
            value.to_string()
        };
        let binding = format!("{key}={literal}");
        args.push(format!("--set '{}'", binding.replace('\'', "'\\''")));
    }
    Some(format!("provenant run {template} {}", args.join(" ")))
}

impl std::fmt::Display for ParameterRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(node) = &self.node {
            write!(f, "node {node}: ")?;
        }
        let template = &self.template;
        match &self.fault {
            ParameterFault::NotTable => write!(f, "template {template} parameters must be a table"),
            ParameterFault::Unknown {
                key,
                accepted,
                suggestion,
            } => {
                match key {
                    Some(key) => write!(f, "template {template} has no parameter {key}")?,
                    None => write!(f, "template {template} has no such parameter")?,
                }
                if accepted.is_empty() {
                    return write!(f, "; template {template} takes no parameters");
                }
                write!(f, "; accepted parameters: {}", accepted.join(", "))?;
                match suggestion {
                    Some(name) => write!(f, "; did you mean {name}?"),
                    None => Ok(()),
                }
            }
            ParameterFault::Missing { key, keys, example } => {
                let list = if keys.is_empty() {
                    std::slice::from_ref(key)
                } else {
                    keys.as_slice()
                };
                if list.len() > 1 {
                    write!(
                        f,
                        "template {template} requires parameters {}",
                        list.join(", ")
                    )?;
                } else {
                    write!(f, "template {template} requires parameter {}", list[0])?;
                }
                if let Some(example) = example {
                    write!(f, "; example: {}", example.0)?;
                }
                Ok(())
            }
            ParameterFault::Shape { key, expected } => {
                write!(f, "template {template} parameter {key} expects {expected}")
            }
            ParameterFault::When(refusal) => {
                let WhenRefusal {
                    reason,
                    key,
                    accepted,
                    suggestion,
                } = &**refusal;
                let name = key.as_deref().unwrap_or("a name");
                match reason {
                    WhenFault::NotTable => {
                        write!(f, "when must be a table of name = value conditions")
                    }
                    WhenFault::Unknown => {
                        write!(
                            f,
                            "when names {name}, which is not a parameter or launch value here"
                        )?;
                        if !accepted.is_empty() {
                            write!(f, "; available: {}", accepted.join(", "))?;
                        }
                        match suggestion {
                            Some(near) => write!(f, "; did you mean {near}?"),
                            None => Ok(()),
                        }
                    }
                    WhenFault::NotScalar => {
                        write!(f, "when {name} must expect a string, number or boolean")
                    }
                    WhenFault::Unsupported => {
                        write!(f, "when cannot be combined with this node's construct")
                    }
                }
            }
        }
    }
}

/// A compile failure. A refused parameter keeps its structure so the front
/// door can name it; everything else stays a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompileError {
    Message(String),
    Parameter(ParameterRefusal),
}

impl From<String> for CompileError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for CompileError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_owned())
    }
}

impl From<ParameterRefusal> for CompileError {
    fn from(refusal: ParameterRefusal) -> Self {
        Self::Parameter(refusal)
    }
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::Parameter(refusal) => refusal.fmt(f),
        }
    }
}

/// The declared name closest to an unknown key. A key that extends a declared
/// name with a dot (`subject.commit`) matches that name; otherwise the shared
/// close-match ranker decides.
fn nearest_name<'a>(key: &str, accepted: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let accepted: Vec<&'a str> = accepted.into_iter().collect();
    let extended = accepted.iter().copied().filter(|name| {
        key.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
    });
    extended
        .min()
        .or_else(|| close_matches(key, accepted).first().copied())
        .map(str::to_owned)
}

/// Up to three declared names close to `key`, ranked by the shared ranker.
fn nearest_names<'a>(key: &str, accepted: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    close_matches(key, accepted).into_iter().take(3).collect()
}

/// The longest graph name. A name is a graph's id, so it also bounds the
/// `NAME-k` suffix a changed replay appends.
pub const MAX_GRAPH_NAME_BYTES: usize = 48;

/// Validate a graph name, folding capitals to lower case with a warning.
/// A name starts with a letter and holds letters, digits and single hyphens.
pub fn fold_graph_name(name: &str) -> Result<String, &'static str> {
    if name.is_empty() || name.len() > MAX_GRAPH_NAME_BYTES {
        return Err("a graph name is 1 to 48 bytes");
    }
    if !name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
    {
        return Err("a graph name starts with a letter");
    }
    let Some((folded, changed)) = valid_name(name) else {
        return Err(
            "a graph name holds letters, digits and single hyphens, and does not end in a hyphen",
        );
    };
    if folded.contains('_') || folded.contains("--") || folded.ends_with('-') {
        return Err(
            "a graph name holds letters, digits and single hyphens, and does not end in a hyphen",
        );
    }
    if changed {
        warn(
            Warning::new(
                NAME_CASE_FOLDED,
                format!("folded `{name}` to `{folded}`"),
                provenant_records::warning::detected_source(NAME_CASE_FOLDED),
            )
            .subject(folded.clone()),
        );
    }
    Ok(folded)
}

/// The handle a host assigns to an unnamed graph of `template`: dots and other
/// separators become hyphens, so `review.adversarial` reads `review-adversarial`.
pub fn default_graph_base(template: &str) -> String {
    let mut base = String::new();
    for character in template.chars() {
        if character.is_ascii_alphanumeric() {
            base.push(character.to_ascii_lowercase());
        } else if !base.ends_with('-') && !base.is_empty() {
            base.push('-');
        }
    }
    let base = base.trim_end_matches('-');
    if !base.starts_with(|first: char| first.is_ascii_lowercase()) {
        return "graph".into();
    }
    // Leave room for `-K` within the name limit.
    base.chars()
        .take(MAX_GRAPH_NAME_BYTES - 6)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// The number `k` when `id` is `base-k`, the form a family member takes.
fn family_suffix(base: &str, id: &str) -> Option<u64> {
    let digits = id.strip_prefix(base)?.strip_prefix('-')?;
    (!digits.is_empty()
        && !digits.starts_with('0')
        && digits.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| digits.parse().ok())
    .flatten()
}

/// What a named launch does about the graphs already holding its name's family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameDecision {
    /// A graph of the family already holds this digest; start nothing.
    Replay(String),
    /// Start a new graph under this id. `taken` is the family member that
    /// forced a suffix, when the plain name was already in use.
    Create { id: String, taken: Option<String> },
}

/// Where `input` lands among `existing` graph ids. `digest_of` reads the replay
/// digest of one graph, `None` when it has none. A named launch looks for its
/// digest in `NAME`, `NAME-2`, `NAME-3` and so on before taking the next free
/// `NAME-k`; an unnamed launch (`replay` false) never replays and takes the
/// next unused `BASE-K`, counted from 1.
pub fn decide_graph_name(
    base: &str,
    digest: &str,
    replay: bool,
    existing: &[String],
    mut digest_of: impl FnMut(&str) -> Option<String>,
) -> Result<NameDecision, String> {
    let family: Vec<&String> = existing
        .iter()
        .filter(|id| {
            id.as_str() == base
                || family_suffix(base, id).is_some_and(|k| k >= if replay { 2 } else { 1 })
        })
        .collect();
    if replay {
        for id in &family {
            if digest_of(id).is_some_and(|stored| stored == digest) {
                return Ok(NameDecision::Replay((*id).clone()));
            }
        }
        if family.is_empty() {
            return Ok(NameDecision::Create {
                id: base.to_owned(),
                taken: None,
            });
        }
    }
    let next = family
        .iter()
        .filter_map(|id| family_suffix(base, id))
        .max()
        .map_or(if replay { 2 } else { 1 }, |last| last + 1)
        .max(if replay { 2 } else { 1 });
    let id = format!("{base}-{next}");
    if id.len() > MAX_GRAPH_NAME_BYTES {
        return Err(format!(
            "graph name {base} has no room for a -{next} suffix within {MAX_GRAPH_NAME_BYTES} bytes; use a shorter --name"
        ));
    }
    Ok(NameDecision::Create {
        id,
        taken: replay.then(|| base.to_owned()),
    })
}

/// Review protocol selected by a template, inherited by dotted flavours.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewBehaviour {
    Lens,
    Verify,
    Synthesis,
}

impl ReviewBehaviour {
    fn apply(self, node: &mut Map<String, Value>) {
        let instruction = match self {
            Self::Lens => {
                "Report concrete defects against the pinned subject and base. Include id, severity, file, summary, status, evidence and proposed_fix for each finding; line is optional. Include trigger {sequence: one string naming the real steps reaching the state in order, reach: default_path or operator_mistake or attacker_or_unreachable, observed: boolean}. Severity applies regardless of trigger or reach; ADR 0035 boundary breaches (class boundary) and data loss (class data_loss) retain their blocking override. Use kind spec_defect for evidenced specification problems routed to the chair. Set design_defect=true with evidence when the design cannot hold or findings share a flaw, and name the invariant in the top-level `class` of each finding and the structural alternative."
            }
            Self::Verify => {
                "Check every input finding against the pinned subject and its callers. Preserve its exact qualified id and evidence. Set verification to upheld, falsified or unverifiable, and include a non-empty top-level `reason` explaining that verification; this field is separate from `triage.reason`. For newly discovered findings set verification=new and include a non-empty top-level `reason`. For every finding emit triage {decision: confirmed or rejected, reason: code evidence, worth_fixing: boolean, root_cause: invariant under repair, blocking_class: acceptance or default_path_defect or boundary or data_loss or none, shared_flaw: boolean} and set top-level `class` to the named invariant. Two distinct findings with the same invariant are one shared flaw and route to design. Rejected findings stay in the record. Check the trigger sequence and reach; severity applies regardless of trigger or reach, and ADR 0035 boundaries and data loss retain their blocking override."
            }
            Self::Synthesis => {
                "Reconcile every input finding by code evidence. Preserve each input's exact qualified id. Every findings entry, including any new finding, must have a top-level disposition of accepted, rejected or deferred and a non-empty top-level `reason` explaining that disposition. This top-level field is separate from `triage.reason`. Emit checked triage for every finding: decision confirmed or rejected, reason, worth_fixing boolean, root_cause naming the invariant, blocking_class acceptance/default_path_defect/boundary/data_loss/none, shared_flaw boolean, and set top-level `class` to the named invariant. Two distinct findings with the same invariant are one shared flaw and route to design. Group confirmed worthwhile findings by shared cause before a writer starts. Keep rejected findings in the record. Evaluate disputed repair_items by evidence; a dispute is not automatically unresolved; a fix round must return sweep, sites and pin for each invariant. A design-cannot-hold outcome or shared design flaw routes to principal design. Never decide by majority vote."
            }
        };
        node.remove("role");
        node.insert("review_behaviour".into(), serde_json::json!(self));
        node.insert("access".into(), "read_only".into());
        node.insert("require_findings".into(), true.into());
        node.insert("required_verdict".into(), "VERDICT: PASS".into());
        if self != Self::Lens {
            node.remove("review_lens");
        }
        if self == Self::Synthesis {
            node.insert("kind".into(), "synthesise".into());
            node.insert(
                "dispositions".into(),
                serde_json::json!(["accepted", "rejected", "deferred"]),
            );
        }
        let prompt = node.entry("prompt").or_insert_with(|| "".into());
        let brief = prompt.as_str().unwrap_or_default();
        *prompt = format!("{brief}\n{instruction}\nReturn a fenced findings JSON block with schema_version 1 and a findings array (at most 32 entries). Use [] when clean. Keep qualified IDs and propagation markers. Read full member results and the input index when bounded exports are truncated; disclose unavailable evidence and lenses. For overflow, follow the supplied DISPOSITION protocol. PASS requires complete acceptance evidence and no repair-eligible findings; missing evidence is INCONCLUSIVE. {}", super::review::VERDICT_LAST).into();
    }
}

pub(super) fn review_behaviour(node: &PlannedNode) -> Option<ReviewBehaviour> {
    node.review_behaviour
}

pub(super) fn review_verifier(node: &PlannedNode) -> bool {
    review_behaviour(node) == Some(ReviewBehaviour::Verify)
        || node.role.as_deref() == Some("review.verify")
}

pub(super) fn review_node(node: &PlannedNode) -> bool {
    node.delivery_review.is_some()
        || review_behaviour(node).is_some()
        || node.role.as_deref().is_some_and(|role| {
            role == "lens" || role.starts_with("lens.") || role.starts_with("review.")
        })
}

/// Optional compiler behaviour declared by a composite template.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompositeBehaviour {
    #[serde(rename = "panel")]
    ReviewPanel,
    Repair,
    ReviewRepair,
}

/// The successes a review panel of `lenses` members needs by default: all but
/// one, never fewer than one. Panel selection and template lowering both read
/// this, so a launch and a compiled panel cannot disagree.
#[must_use]
pub fn default_review_minimum(lenses: usize) -> usize {
    lenses.saturating_sub(1).max(1)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewCoverageFloor {
    hard: bool,
    minimum: usize,
    required_lenses: Vec<String>,
}

/// One template document. A leaf sets `brief` (and usually `tier`); a
/// composite sets `nodes`. Nodes stay JSON until their parameters are bound,
/// because a typed list field such as `write_scope` may be one `${scope}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composite_behaviour: Option<CompositeBehaviour>,
    /// Caller behaviour when this template starts a graph run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<provenant_records::lane_contract::LaunchMode>,
    /// Default pull-request policy for writer nodes expanded from this template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_policy: Option<provenant_config::PrPolicy>,
    /// Review output protocol, enforced independently of the brief.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewBehaviour>,
    /// Review convergence values supplied by this template layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicyOverride>,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Set when templates travel as a list, as in a planner catalogue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, TemplateParameter>,
    #[serde(default, alias = "prompt", skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    /// Route alias for the leaf: `junior`, `senior`, `principal` or `web`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessMode>,
    /// Outputs the leaf promises. `findings` makes the findings block required.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputKind>,
    /// Executor for a deterministic or planning leaf (`gate`, `land`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<NodeKind>,
    /// Further compiled-node fields for a leaf, such as `condition` or `plan`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub node: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<Value>,
    /// Composite exports; absent, every sink exports its result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<GraphInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ok: Option<usize>,
    /// Reduce exported review verdicts without a synthesis attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_verdict: Option<bool>,
}

impl Template {
    /// Whether a launch of this template accepts host-pinned review refs.
    /// Review leaves carry a review protocol; the full review panel carries
    /// the same launch contract through its composite behaviour.
    pub fn accepts_review_range(&self) -> bool {
        self.review.is_some() || self.composite_behaviour == Some(CompositeBehaviour::ReviewPanel)
    }

    pub fn from_toml(text: &str) -> Result<Self, String> {
        let template: Self =
            toml_edit::de::from_str(text).map_err(|error| format!("invalid template: {error}"))?;
        template.check()?;
        Ok(template)
    }

    pub fn is_composite(&self) -> bool {
        !self.nodes.is_empty()
    }

    /// The launch mode this template declares: its `mode` metadata
    /// when set, otherwise the shape default (a composite returns a handle,
    /// a leaf runs inline). A user template marked `handle` therefore
    /// returns a handle with no code change.
    pub fn launch_mode(&self) -> LaunchMode {
        self.mode.unwrap_or(if self.is_composite() {
            LaunchMode::Handle
        } else {
            LaunchMode::Inline
        })
    }

    /// Whether this template is an implementation template, read from its
    /// declared metadata rather than its name: it declares the boolean
    /// `plan` parameter the implementation boundary binds.
    pub fn is_implementation_template(&self) -> bool {
        self.parameters
            .get("plan")
            .is_some_and(|parameter| parameter.kind == ParameterKind::Boolean)
    }

    /// Type one binding that arrived as text, as `--set NAME=VALUE` does. A
    /// string parameter takes the text as written; an integer, number, boolean,
    /// list or table parses it as TOML and must come out as that kind. A name the
    /// template does not declare, and a value that is not text, pass through for
    /// the compiler to judge. A refusal quotes the declaration, never the text.
    pub fn type_binding(
        &self,
        template: &str,
        name: &str,
        value: Value,
    ) -> Result<Value, ParameterRefusal> {
        let (Some(parameter), Value::String(text)) = (self.parameters.get(name), &value) else {
            return Ok(value);
        };
        if parameter.kind == ParameterKind::String {
            return Ok(value);
        }
        let parsed = toml_edit::de::from_str::<Value>(&format!("value = {text}"))
            .ok()
            .and_then(|mut table| table.get_mut("value").map(Value::take));
        let fits = parsed.as_ref().is_some_and(|parsed| match parameter.kind {
            ParameterKind::String => true,
            ParameterKind::Integer => parsed.is_i64() || parsed.is_u64(),
            ParameterKind::Number => parsed.is_number(),
            ParameterKind::Boolean => parsed.is_boolean(),
            ParameterKind::List => parsed.is_array(),
            ParameterKind::Table => parsed.is_object(),
        });
        match parsed {
            Some(parsed) if fits => Ok(parsed),
            _ => Err(ParameterRefusal {
                node: None,
                template: template.to_owned(),
                fault: ParameterFault::Shape {
                    key: name.to_owned(),
                    expected: parameter.expected(),
                },
            }),
        }
    }

    /// Structural checks every layer shares.
    pub fn check(&self) -> Result<(), String> {
        if let Some(name) = self.extra.keys().next() {
            return Err(format!("unknown template field {name}"));
        }
        if self.is_composite()
            && (self.brief.is_some() || self.tier.is_some() || self.review.is_some())
        {
            return Err("a template sets either a leaf brief and tier or nodes, not both".into());
        }
        for (name, parameter) in &self.parameters {
            if !valid_identifier(name) {
                return Err(format!("template parameter name {name:?} is invalid"));
            }
            if let Some(default) = &parameter.default {
                check_value(parameter, default)
                    .map_err(|reason| format!("template parameter {name} default {reason}"))?;
            }
            if parameter
                .min
                .as_ref()
                .is_some_and(|value| !value.is_number())
                || parameter
                    .max
                    .as_ref()
                    .is_some_and(|value| !value.is_number())
            {
                return Err(format!("template parameter {name} bound must be a number"));
            }
            if let (Some(min), Some(max)) = (
                parameter.min.as_ref().and_then(Value::as_f64),
                parameter.max.as_ref().and_then(Value::as_f64),
            ) && min > max
            {
                return Err(format!("template parameter {name} bounds are reversed"));
            }
            if parameter
                .allowed
                .iter()
                .any(|value| !value.is_number() && !value.is_string())
            {
                return Err(format!("template parameter {name} enum must be scalar"));
            }
        }
        let mut ids = BTreeSet::new();
        for node in &self.nodes {
            let id = node
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| valid_identifier(id))
                .ok_or("template node requires a valid id")?;
            if !ids.insert(id) {
                return Err(format!("template node {id} is repeated"));
            }
        }
        for export in &self.exports {
            if !ids.contains(export.node.as_str()) || export.outputs.is_empty() {
                return Err(format!(
                    "template export {} must select outputs of a template node",
                    export.node
                ));
            }
        }
        let mut names = Vec::new();
        placeholders(&serde_json::to_value(self).unwrap_or_default(), &mut names)?;
        if let Some(name) = names
            .iter()
            .find(|name| *name != ITEM && !self.parameters.contains_key(name.as_str()))
        {
            return Err(format!("template uses undeclared parameter {name}"));
        }
        Ok(())
    }

    /// A template whose parameters an untrusted author supplies, such as a
    /// planner catalogue entry, cannot vary authority by parameter: access,
    /// role, source, roots and routes are fixed text, apart from a route or
    /// read root drawn from a closed string enum.
    pub fn check_authority(&self) -> Result<(), String> {
        fn check_node(template: &Template, node: &Value) -> Result<(), String> {
            if let Some(fields) = node.as_object() {
                check_extensions(fields)?;
            }
            for key in [
                "kind",
                "access",
                "role",
                "source",
                "read_roots",
                "attachments",
                "fixture",
                "route",
                "routes",
                "tier",
                "use",
            ] {
                let mut named = Vec::new();
                if let Some(value) = node.get(key) {
                    placeholders(value, &mut named)?;
                }
                let closed = matches!(key, "route" | "routes" | "read_roots" | "tier")
                    && named.iter().all(|name| {
                        template.parameters.get(name).is_some_and(|parameter| {
                            parameter.kind == ParameterKind::String
                                && !parameter.allowed.is_empty()
                                && parameter.allowed.iter().all(Value::is_string)
                        })
                    });
                if !named.is_empty() && !closed {
                    return Err(format!(
                        "template cannot vary authority field {key} by parameter"
                    ));
                }
                if key == "read_roots" && !named.is_empty() {
                    closed_read_roots(template, node)?;
                }
            }
            for children in [node.pointer("/composite/nodes"), node.pointer("/loop/body")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_array)
            {
                for child in children {
                    check_node(template, child)?;
                }
            }
            for key in ["panel_templates", "lens_templates"] {
                if let Some(templates) = node.get(key).and_then(Value::as_object) {
                    for nested in templates.values().filter(|nested| !nested.is_null()) {
                        check_node(template, nested)?;
                    }
                }
            }
            Ok(())
        }
        self.check()?;
        for node in &self.nodes {
            check_node(self, node)?;
        }
        let mut leaf = Map::new();
        leaf.insert("access".into(), serde_json::json!(self.access));
        leaf.insert("tier".into(), serde_json::json!(self.tier));
        leaf.insert("kind".into(), serde_json::json!(self.kind));
        leaf.extend(self.node.clone());
        check_node(self, &Value::Object(leaf))
    }

    /// Effective parameters: supplied values over defaults, each checked.
    pub fn bind(
        &self,
        name: &str,
        supplied: &Value,
    ) -> Result<Map<String, Value>, ParameterRefusal> {
        let refuse = |fault: ParameterFault| ParameterRefusal {
            node: None,
            template: name.to_owned(),
            fault,
        };
        let supplied = match supplied {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            _ => return Err(refuse(ParameterFault::NotTable)),
        };
        if let Some(unknown) = supplied
            .keys()
            .find(|key| !self.parameters.contains_key(key.as_str()))
        {
            let accepted: Vec<String> = self.parameters.keys().cloned().collect();
            return Err(refuse(ParameterFault::Unknown {
                key: valid_identifier(unknown).then(|| unknown.clone()),
                suggestion: nearest_name(unknown, self.parameters.keys().map(String::as_str)),
                accepted,
            }));
        }
        let mut missing = Vec::new();
        for (key, parameter) in &self.parameters {
            if supplied.get(key).or(parameter.default.as_ref()).is_none() {
                missing.push(key.clone());
            }
        }
        if !missing.is_empty() {
            let key = missing[0].clone();
            let example = template_example(name, &self.parameters, &supplied, &missing);
            return Err(refuse(ParameterFault::Missing {
                key,
                keys: missing,
                example: example.map(|value| Box::new(ParameterExample(value))),
            }));
        }
        let mut effective = Map::new();
        for (key, parameter) in &self.parameters {
            let Some(value) = supplied.get(key).or(parameter.default.as_ref()) else {
                continue;
            };
            if check_value(parameter, value).is_err() {
                return Err(refuse(ParameterFault::Shape {
                    key: key.clone(),
                    expected: parameter.expected(),
                }));
            }
            effective.insert(key.clone(), value.clone());
        }
        Ok(effective)
    }

    /// One summary line per parameter, for planner briefs and `templates`.
    pub fn parameter_summary(&self) -> String {
        self.parameters
            .iter()
            .map(|(name, parameter)| {
                let mut details = vec![match &parameter.default {
                    Some(value) => format!("default={value}"),
                    None => "required".into(),
                }];
                if let Some(value) = &parameter.min {
                    details.push(format!("min={value}"));
                }
                if let Some(value) = &parameter.max {
                    details.push(format!("max={value}"));
                }
                if !parameter.allowed.is_empty() {
                    details.push(format!("enum={}", Value::Array(parameter.allowed.clone())));
                }
                if let Some(doc) = &parameter.doc {
                    details.push(doc.clone());
                }
                format!("{name}:{} ({})", parameter.kind.name(), details.join(", "))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A flavour over its base: set fields win, parameters and leaf fields merge.
    fn flavour(mut base: Self, own: &Self) -> Self {
        base.extra.extend(own.extra.clone());
        base.composite_behaviour = own.composite_behaviour.or(base.composite_behaviour);
        base.mode = own.mode.or(base.mode);
        base.pr_policy = own.pr_policy.or(base.pr_policy);
        base.review = own.review.or(base.review);
        if let Some(own_policy) = &own.review_policy {
            let policy = base
                .review_policy
                .get_or_insert_with(ReviewPolicyOverride::default);
            if let Some(value) = own_policy.later_rounds {
                policy.later_rounds = Some(value);
            }
            if let Some(value) = &own_policy.adjudicator_route {
                policy.adjudicator_route = Some(value.clone());
            }
            if let Some(value) = own_policy.accept_below {
                policy.accept_below = Some(value);
            }
            if let Some(value) = own_policy.evidence_retries {
                policy.evidence_retries = Some(value);
            }
            if let Some(value) = own_policy.lens_retry {
                policy.lens_retry = Some(value);
            }
        }
        base.name = own.name.clone().or(base.name);
        base.doc = own.doc.clone().or(base.doc);
        base.parameters.extend(own.parameters.clone());
        base.brief = own.brief.clone().or(base.brief);
        base.tier = own.tier.clone().or(base.tier);
        base.access = own.access.or(base.access);
        if !own.outputs.is_empty() {
            base.outputs = own.outputs.clone();
        }
        base.kind = own.kind.or(base.kind);
        merge_node_fields(&mut base.node, &own.node);
        if own.is_composite() {
            base.nodes = own.nodes.clone();
            base.exports = own.exports.clone();
            base.brief = None;
            base.tier = None;
        }
        base.min_ok = own.min_ok.or(base.min_ok);
        base.reduce_verdict = own.reduce_verdict.or(base.reduce_verdict);
        base
    }
}

/// The shared vocabulary for where a template was defined. Exposed here so a
/// caller that already names `graph::template::Layer` keeps naming the one
/// shared type; the old four-variant enum is gone.
pub use provenant_records::Layer;

/// The layers a template can be declared in, lowest first. A later layer
/// shadows an earlier one, and the rank keeps that order in one place.
/// Spec: docs/specs/state.md#every-setting-reports-its-layer
pub const TEMPLATE_PRECEDENCE: Precedence =
    Precedence(&[Layer::Default, Layer::Host, Layer::Project, Layer::Launch]);

fn layer_rank(layer: Layer) -> usize {
    TEMPLATE_PRECEDENCE
        .0
        .iter()
        .position(|candidate| *candidate == layer)
        .unwrap_or(usize::MAX)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TemplateLibrary {
    entries: BTreeMap<String, BTreeMap<usize, (Layer, Template)>>,
}

const BUNDLED: &[(&str, &str)] = &[
    ("task", include_str!("../../assets/templates/task.toml")),
    ("smoke", include_str!("../../assets/templates/smoke.toml")),
    (
        "steward",
        include_str!("../../assets/templates/steward.toml"),
    ),
    ("plan", include_str!("../../assets/templates/plan.toml")),
    (
        "explore",
        include_str!("../../assets/templates/explore.toml"),
    ),
    (
        "research",
        include_str!("../../assets/templates/research.toml"),
    ),
    ("design", include_str!("../../assets/templates/design.toml")),
    (
        "implement",
        include_str!("../../assets/templates/implement.toml"),
    ),
    (
        "implement.fix",
        include_str!("../../assets/templates/implement.fix.toml"),
    ),
    ("review", include_str!("../../assets/templates/review.toml")),
    (
        "review.verify",
        include_str!("../../assets/templates/review.verify.toml"),
    ),
    (
        "review.synthesis",
        include_str!("../../assets/templates/review.synthesis.toml"),
    ),
    (
        "review.security",
        include_str!("../../assets/templates/review.security.toml"),
    ),
    (
        "implement.plan",
        include_str!("../../assets/templates/implement.plan.toml"),
    ),
    (
        "implement.issue",
        include_str!("../../assets/templates/implement.issue.toml"),
    ),
    (
        "review.correctness",
        include_str!("../../assets/templates/review.correctness.toml"),
    ),
    (
        "review.tests",
        include_str!("../../assets/templates/review.tests.toml"),
    ),
    (
        "review.contract",
        include_str!("../../assets/templates/review.contract.toml"),
    ),
    (
        "review.design",
        include_str!("../../assets/templates/review.design.toml"),
    ),
    (
        "review.adversarial",
        include_str!("../../assets/templates/review.adversarial.toml"),
    ),
    ("verify", include_str!("../../assets/templates/verify.toml")),
    (
        "synthesise",
        include_str!("../../assets/templates/synthesise.toml"),
    ),
    ("repair", include_str!("../../assets/templates/repair.toml")),
];

pub fn valid_template_name(name: &str) -> bool {
    name.len() <= 64
        && name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
}

impl TemplateLibrary {
    pub fn new() -> Self {
        Self::default()
    }

    /// The node library shipped with Provenant.
    pub fn bundled() -> Self {
        let mut library = Self::new();
        for (name, text) in BUNDLED {
            // Bundled assets are checked by the template tests.
            if let Ok(template) = Template::from_toml(text) {
                library
                    .entries
                    .entry((*name).into())
                    .or_default()
                    .insert(layer_rank(Layer::Default), (Layer::Default, template));
            }
        }
        // Invalid bundled assets are detected by the catalogue tests.
        let _ = composites::install(&mut library);
        library
    }

    pub fn insert(&mut self, layer: Layer, name: &str, template: Template) -> Result<(), String> {
        if !TEMPLATE_PRECEDENCE.0.contains(&layer) {
            return Err(format!("template layer {} is not declared", layer.as_str()));
        }
        if !valid_template_name(name) {
            return Err(format!("template name {name:?} is invalid"));
        }
        template
            .check()
            .map_err(|error| format!("template {name}: {error}"))?;
        self.entries
            .entry(name.into())
            .or_default()
            .insert(layer_rank(layer), (layer, template));
        Ok(())
    }

    pub fn insert_toml(&mut self, layer: Layer, name: &str, text: &str) -> Result<(), String> {
        let template = Template::from_toml(text).map_err(|error| format!("{name}: {error}"))?;
        self.insert(layer, name, template)
    }

    /// Load `<name>.toml` files from one directory. A missing directory is empty.
    pub fn load_dir(&mut self, layer: Layer, directory: &std::path::Path) -> Result<usize, String> {
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(format!("{}: {error}", directory.display())),
        };
        let mut paths: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
            .collect();
        paths.sort();
        for path in &paths {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| format!("{}: template name is not UTF-8", path.display()))?;
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            self.insert_toml(layer, name, &text)
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
        Ok(paths.len())
    }

    /// This library with `templates` added at `layer`.
    pub fn with(
        &self,
        layer: Layer,
        templates: &BTreeMap<String, Template>,
    ) -> Result<Self, String> {
        let mut library = self.clone();
        for (name, template) in templates {
            library.insert(layer, name, template.clone())?;
        }
        Ok(library)
    }

    /// Effective layers, retaining flavour overrides for deterministic replay.
    pub fn snapshot(&self) -> BTreeMap<String, Template> {
        self.entries
            .keys()
            .filter_map(|name| {
                self.resolved_own(name)
                    .map(|template| (name.clone(), template))
            })
            .collect()
    }

    pub fn snapshot_layers(&self) -> BTreeMap<String, Layer> {
        self.entries
            .keys()
            .filter_map(|name| self.layer(name).map(|layer| (name.clone(), layer)))
            .collect()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    fn unknown_name_message(&self, name: &str, base: Option<&str>) -> String {
        let list_all = base.is_some();
        let (label, candidates): (String, Vec<&str>) = match base {
            Some(base) => (
                format!("known {base} flavours"),
                self.names()
                    .filter(|candidate| {
                        candidate
                            .strip_prefix(base)
                            .is_some_and(|suffix| suffix.starts_with('.'))
                    })
                    .collect(),
            ),
            None => ("known templates".into(), self.names().collect()),
        };
        let suggestions = if list_all {
            candidates
        } else {
            nearest_names(name, candidates)
        };
        if suggestions.is_empty() {
            match base {
                Some(base) => {
                    format!("unknown template {name}; base template {base} has no known flavours")
                }
                None => format!("unknown template {name}; no known templates are available"),
            }
        } else {
            format!(
                "unknown template {name}; {label}: {}",
                suggestions.join(", ")
            )
        }
    }

    /// The layer that supplies `name` itself, ignoring its base.
    pub fn layer(&self, name: &str) -> Option<Layer> {
        self.entries
            .get(name)
            .and_then(|layers| layers.values().next_back().map(|(layer, _)| *layer))
    }

    /// The effective template for `name`, merged with the family's one
    /// declaration so the table, not the map's insertion order, decides.
    fn resolved_own(&self, name: &str) -> Option<Template> {
        use provenant_records::{Source, Sourced, warn_ignored};
        let layers = self.entries.get(name)?;
        let candidates = layers.values().map(|(layer, template)| Sourced {
            value: template.clone(),
            source: Source {
                layer: *layer,
                origin: None,
            },
        });
        let merge = TEMPLATE_PRECEDENCE.merge(candidates);
        warn_ignored(&merge.ignored, "graph template");
        merge.winner.map(|winner| winner.value)
    }

    /// Resolve a name, applying each flavour over its base.
    pub fn resolve(&self, name: &str) -> Result<Template, String> {
        if !valid_template_name(name) {
            return Err(
                "invalid template name; use letters, digits, underscores, hyphens and dots".into(),
            );
        }
        let own = self.resolved_own(name);
        match name.rsplit_once('.') {
            Some((base, _)) => {
                if self.resolved_own(base).is_none() {
                    return Err(self.unknown_name_message(name, None));
                }
                let base = self.resolve(base)?;
                let own = own.ok_or_else(|| {
                    let base_name = name.rsplit_once('.').map(|(base, _)| base);
                    self.unknown_name_message(name, base_name)
                })?;
                Ok(Template::flavour(base, &own))
            }
            None => own.ok_or_else(|| self.unknown_name_message(name, None)),
        }
    }
}

/// Launch-time inputs to compilation.
#[derive(Clone, Copy, Debug)]
pub struct Compiler<'a> {
    pub library: &'a TemplateLibrary,
    /// Lists for `over = "@name"`, chosen by the host at launch.
    pub resolvers: &'a BTreeMap<String, Vec<String>>,
}

static NO_RESOLVERS: BTreeMap<String, Vec<String>> = BTreeMap::new();

pub(super) fn apply_pr_policy_default(
    node: &mut Value,
    inherited: Option<provenant_config::PrPolicy>,
    library: Option<&TemplateLibrary>,
) {
    let Some(fields) = node.as_object_mut() else {
        return;
    };
    let own = library.and_then(|library| {
        fields
            .get(TEMPLATE_FIELD)
            .and_then(Value::as_str)
            .and_then(|name| library.resolve(name).ok())
            .and_then(|template| template.pr_policy)
    });
    let policy = own.or(inherited);
    for (container, members) in [("composite", "nodes"), ("loop", "body")] {
        if let Some(children) = fields
            .get_mut(container)
            .and_then(|value| value.get_mut(members))
            .and_then(Value::as_array_mut)
        {
            for child in children {
                apply_pr_policy_default(child, policy, library);
            }
        }
    }
    if let Some(policy) = policy
        && fields.get("access").and_then(Value::as_str) == Some("worktree_write")
    {
        let attempt = fields
            .entry("attempt")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(attempt) = attempt.as_object_mut() {
            attempt
                .entry("template_pr_policy")
                .or_insert_with(|| Value::String(policy.as_str().to_owned()));
        }
    }
}

/// One batch item: its key and its per-item configuration overrides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BatchItemSpec {
    pub id: String,
    pub brief: Option<String>,
    pub route: Option<Value>,
    pub write_scope: Option<Vec<String>>,
    pub after: Vec<String>,
    pub with: Map<String, Value>,
}

type BatchItem = BatchItemSpec;

impl<'a> Compiler<'a> {
    pub fn new(library: &'a TemplateLibrary) -> Self {
        Self {
            library,
            resolvers: &NO_RESOLVERS,
        }
    }

    /// Lower one node document to compiled-node JSON. A raw node with no
    /// `use`, `over` or `repeat` passes through unchanged, apart from nested
    /// composite and loop members, which are lowered in turn.
    pub fn lower(&self, node: &Value) -> Result<Value, CompileError> {
        self.lower_in(node, &Map::new(), &mut Vec::new())
    }

    pub fn compile(&self, node: &Value) -> Result<GraphNode, CompileError> {
        let lowered = self.lower(node)?;
        let id = lowered
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>")
            .to_owned();
        serde_json::from_value(lowered)
            .map_err(|error| CompileError::from(format!("node {id}: {error}")))
    }

    pub fn compile_all(&self, nodes: &[Value]) -> Result<Vec<GraphNode>, CompileError> {
        nodes.iter().map(|node| self.compile(node)).collect()
    }

    fn lower_in(
        &self,
        raw: &Value,
        bindings: &Map<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<Value, CompileError> {
        if stack.len() > MAX_TEMPLATE_DEPTH {
            return Err(format!(
                "template nesting exceeds {MAX_TEMPLATE_DEPTH} levels: {}",
                stack.join(" > ")
            )
            .into());
        }
        let object = raw.as_object().ok_or("template node must be a table")?;
        if object.contains_key("use") || !stack.is_empty() {
            check_authored_fields(
                object,
                object
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>"),
                true,
                !stack.is_empty(),
            )?;
        }
        // A constrained direct review uses the same host-resolved panel as an
        // explicit fan-out. Keep ordinary leaf reviews unchanged, and do not
        // expand the individual lens copies a second time.
        if !object.contains_key("over")
            && object.get("use").and_then(Value::as_str) == Some("review")
            && self.resolvers.contains_key("review-family-resolution")
            && !bindings.contains_key(ITEM)
        {
            let mut panel = object.clone();
            let with = panel
                .entry("with")
                .or_insert_with(|| Value::Object(Map::new()));
            if with.is_null() {
                *with = Value::Object(Map::new());
            }
            let with = with
                .as_object_mut()
                .ok_or("`with` must be a table of template parameters")?;
            with.insert("lens".into(), Value::String("${item}".into()));
            with.entry("advice")
                .or_insert_with(|| serde_json::json!({"resolver": "review-advice-${item}"}));
            return self.lower_over(
                &panel,
                &Value::String("@review-panel".into()),
                bindings,
                stack,
            );
        }
        if let Some(over) = object.get("over") {
            return self.lower_over(object, &interpolate(over, bindings)?, bindings, stack);
        }
        let mut node = Map::new();
        for (key, value) in object {
            let whole_placeholder = value.as_str().is_some_and(|text| {
                text.strip_prefix("${")
                    .and_then(|rest| rest.strip_suffix('}'))
                    .is_some_and(|name| !name.is_empty() && !name.contains(['{', '}']))
            });
            // A planner catalogue keeps its own placeholders for run time.
            let value = if bindings.is_empty() || key == "plan" {
                value.clone()
            } else if key == "prompt" {
                interpolate_prose(value, bindings)?
            } else {
                interpolate(value, bindings)?
            };
            // An empty binding on a whole-placeholder review base means the
            // node has no base. Leave the field out rather than compile an
            // empty reference, which whole-graph admission refuses.
            if whole_placeholder && key == "review_base" && value.as_str() == Some("") {
                continue;
            }
            node.insert(key.clone(), value);
        }
        if object.contains_key("use") || !stack.is_empty() {
            check_authored_fields(
                &node,
                node.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>"),
                true,
                !stack.is_empty(),
            )?;
        }
        self.resolve_when(&mut node, bindings, stack)?;
        if let Some(repeat) = node.remove("repeat") {
            if node.contains_key("when") {
                return Err(self.when_refusal(&node, stack, WhenFault::Unsupported, None, None));
            }
            return self.lower_repeat(node, repeat, stack);
        }
        if let Some(name) = node.remove("use") {
            let name = name
                .as_str()
                .ok_or("`use` must name a template")?
                .to_owned();
            if stack.contains(&name) {
                return Err(format!(
                    "template {name} uses itself: {} > {name}",
                    stack.join(" > ")
                )
                .into());
            }
            let template = self.library.resolve(&name)?;
            let mut with = node.remove("with").unwrap_or(Value::Null);
            if let Some(values) = with.as_object_mut() {
                // A string parameter can bind one launch-time resolver value.
                // Table parameters retain their literal structure.
                for (key, value) in values.iter_mut() {
                    if !template
                        .parameters
                        .get(key)
                        .is_some_and(|parameter| parameter.kind == ParameterKind::String)
                    {
                        continue;
                    }
                    if let Some(resolver) = value
                        .as_object()
                        .filter(|object| object.len() == 1)
                        .and_then(|object| object.get("resolver"))
                        .and_then(Value::as_str)
                    {
                        let items = self.resolvers.get(resolver).ok_or_else(|| {
                            format!("resolver @{resolver} is not available at this launch")
                        })?;
                        if items.len() != 1 {
                            return Err(format!(
                                "resolver @{resolver} must return one parameter value"
                            )
                            .into());
                        }
                        *value = Value::String(items[0].clone());
                    }
                }
            }
            let mut parameters = template.bind(&name, &with).map_err(|mut refusal| {
                refusal.node = node.get("id").and_then(Value::as_str).map(str::to_owned);
                CompileError::Parameter(refusal)
            })?;
            // The surrounding `over` binds item throughout the instantiated
            // template, even when it is not a declared input parameter.
            if let Some(item) = bindings.get(ITEM) {
                parameters.entry(ITEM).or_insert_with(|| item.clone());
            }
            if template.is_implementation_template()
                && with.get("plan").is_none()
                && let Some(default) = self
                    .resolvers
                    .get(IMPLEMENT_PLAN_DEFAULT)
                    .and_then(|v| v.first())
            {
                parameters.insert("plan".into(), Value::Bool(default == "true"));
            }
            if name == "batch"
                && with.get("max_parallel").is_none()
                && let Some(default) = self
                    .resolvers
                    .get(BATCH_MAX_PARALLEL_DEFAULT)
                    .and_then(|v| v.first())
                && let Ok(num) = default.parse::<usize>()
            {
                parameters.insert("max_parallel".into(), Value::Number(num.into()));
            }
            if template.composite_behaviour == Some(CompositeBehaviour::ReviewRepair)
                && with.get("lenses").is_none()
                && let Some(lenses) = self.resolvers.get("review-panel")
            {
                parameters.insert("lenses".into(), serde_json::json!(lenses));
            }
            stack.push(name.clone());
            let lowered = self.instantiate(&name, &template, node, &parameters, stack);
            stack.pop();
            return lowered;
        }
        if node.contains_key("with") {
            return Err("`with` binds the parameters of a `use`d template".into());
        }
        self.finish(node, stack)
    }

    fn when_refusal(
        &self,
        node: &Map<String, Value>,
        stack: &[String],
        reason: WhenFault,
        key: Option<String>,
        accepted: Option<Vec<String>>,
    ) -> CompileError {
        let suggestion = key
            .as_deref()
            .and_then(|key| nearest_name(key, accepted.iter().flatten().map(String::as_str)));
        CompileError::Parameter(ParameterRefusal {
            node: node.get("id").and_then(Value::as_str).map(str::to_owned),
            template: stack.last().cloned().unwrap_or_default(),
            fault: ParameterFault::When(Box::new(WhenRefusal {
                reason,
                key: key.filter(|key| valid_identifier(key)),
                accepted: accepted.unwrap_or_default(),
                suggestion,
            })),
        })
    }

    /// Turn an authored `when` table into resolved terms. Each name is a
    /// parameter of the enclosing template or a launch resolver holding one
    /// value; a list already in resolved form passes through unchanged.
    fn resolve_when(
        &self,
        node: &mut Map<String, Value>,
        bindings: &Map<String, Value>,
        stack: &[String],
    ) -> Result<(), CompileError> {
        let table = match node.get("when") {
            None | Some(Value::Array(_)) => return Ok(()),
            Some(Value::Null) => {
                node.remove("when");
                return Ok(());
            }
            Some(Value::Object(table)) => table.clone(),
            Some(_) => {
                return Err(self.when_refusal(node, stack, WhenFault::NotTable, None, None));
            }
        };
        let available = || -> Vec<String> {
            let mut names: Vec<String> = bindings
                .keys()
                .filter(|name| name.as_str() != ITEM)
                .cloned()
                .chain(
                    self.resolvers
                        .iter()
                        .filter(|(_, values)| values.len() == 1)
                        .map(|(name, _)| name.clone()),
                )
                .collect();
            names.sort();
            names.dedup();
            names.truncate(64);
            names
        };
        let text = |value: &Value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Bool(flag) => Some(flag.to_string()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        let mut terms = Vec::with_capacity(table.len());
        for (name, expected) in &table {
            let expected = text(expected).ok_or_else(|| {
                self.when_refusal(node, stack, WhenFault::NotScalar, Some(name.clone()), None)
            })?;
            let actual = match bindings.get(name).filter(|_| name != ITEM) {
                Some(value) => text(value),
                None => self
                    .resolvers
                    .get(name)
                    .filter(|values| values.len() == 1)
                    .map(|values| values[0].clone()),
            }
            .ok_or_else(|| {
                self.when_refusal(
                    node,
                    stack,
                    WhenFault::Unknown,
                    Some(name.clone()),
                    Some(available()),
                )
            })?;
            terms.push(WhenTerm {
                name: name.clone(),
                expected,
                actual,
            });
        }
        node.insert(
            "when".into(),
            serde_json::to_value(terms).map_err(|error| error.to_string())?,
        );
        Ok(())
    }

    /// `over` copies the node once per item inside a composite boundary, which
    /// keeps the node's identity, dependencies and inputs.
    fn lower_over(
        &self,
        object: &Map<String, Value>,
        over: &Value,
        bindings: &Map<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<Value, CompileError> {
        let mut copy = object.clone();
        copy.remove("over");
        self.resolve_when(&mut copy, bindings, stack)?;
        // A stage whose condition does not hold never runs, so what it fans out
        // over need not be bound at this launch; one placeholder keeps the
        // skipped boundary well formed.
        let skipped = copy
            .get("when")
            .and_then(Value::as_array)
            .is_some_and(|terms| {
                serde_json::from_value::<Vec<WhenTerm>>(Value::Array(terms.clone()))
                    .is_ok_and(|terms| !when::holds(&terms))
            });
        let items = match self.items(over) {
            Ok(items) => items,
            Err(_) if skipped => vec![BatchItemSpec {
                id: "skipped".to_owned(),
                ..Default::default()
            }],
            Err(error) => return Err(error.into()),
        };
        let mut boundary = Map::new();
        // The boundary and every copy share one condition.
        if let Some(when) = copy.get("when") {
            boundary.insert("when".into(), when.clone());
        }
        for key in [
            "id",
            "title",
            "after",
            "depends_on",
            "after_settled",
            "inputs",
            "source",
            "read_roots",
        ] {
            if let Some(value) = copy.remove(key) {
                let value = if bindings.is_empty() {
                    value
                } else {
                    interpolate(&value, bindings)?
                };
                boundary.insert(key.into(), value);
            }
        }
        let min_ok = copy
            .remove("min_ok")
            .map(|value| interpolate(&value, bindings))
            .transpose()?;
        let max_parallel = copy
            .remove("max_parallel")
            .map(|value| interpolate(&value, bindings))
            .transpose()?;
        let reduce_verdict = copy.remove("reduce_verdict");
        // A used template that declares `item` receives it unless set.
        if let Some(name) = copy.get("use").and_then(Value::as_str)
            && self
                .library
                .resolve(name)
                .is_ok_and(|template| template.parameters.contains_key(ITEM))
        {
            let with = copy
                .entry("with")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(with) = with.as_object_mut() {
                with.insert(ITEM.into(), Value::String(format!("${{{ITEM}}}")));
            }
        }
        let mut ids = BTreeSet::new();
        let item_ids: BTreeMap<_, _> = items
            .iter()
            .map(|item| {
                let assigned = if !ids.contains(&item.id) && valid_node_identifier(&item.id) {
                    ids.insert(item.id.clone());
                    item.id.clone()
                } else {
                    item_id(&item.id, &mut ids)
                };
                (item.id.clone(), assigned)
            })
            .collect();
        let mut children = Vec::with_capacity(items.len());
        let lens_panel = over.as_str() == Some("@review-panel")
            && copy
                .get("use")
                .and_then(Value::as_str)
                .and_then(|name| self.library.resolve(name).ok())
                .is_some_and(|template| template.review == Some(ReviewBehaviour::Lens));
        let panel_routes = if lens_panel {
            self.resolvers.get("review-panel-routes")
        } else {
            None
        };
        let coverage_floor = if lens_panel {
            self.resolvers
                .get("review-coverage-floor")
                .and_then(|values| values.first())
                .map(|value| serde_json::from_str::<ReviewCoverageFloor>(value))
                .transpose()
                .map_err(|_| "invalid review coverage floor")?
        } else {
            None
        };
        if panel_routes.is_some_and(|routes| routes.len() != items.len()) {
            return Err("review panel routes do not match its lenses".into());
        }
        for (index, item_spec) in items.iter().enumerate() {
            let mut scoped = bindings.clone();
            scoped.insert(ITEM.into(), Value::String(item_spec.id.clone()));
            if let Some(brief) = &item_spec.brief {
                scoped.insert("brief".into(), Value::String(brief.clone()));
            }
            let mut member = copy.clone();
            if !item_spec.with.is_empty() {
                let with = member
                    .entry("with")
                    .or_insert_with(|| serde_json::json!({}));
                let fields = with.as_object_mut().ok_or("slice `with` must be a table")?;
                fields.extend(item_spec.with.clone());
            }
            if let Some(brief) = &item_spec.brief {
                member.insert("prompt".into(), Value::String(brief.clone()));
            }
            if let Some(route) = &item_spec.route {
                member.remove("tier");
                member.insert("route".into(), route.clone());
            }
            if let Some(write_scope) = &item_spec.write_scope {
                member.insert(
                    "write_scope".into(),
                    serde_json::to_value(write_scope).map_err(|error| error.to_string())?,
                );
            }
            if !item_spec.after.is_empty() {
                if member
                    .get("delivery")
                    .and_then(Value::as_str)
                    .is_some_and(|delivery| delivery.starts_with("integrate:"))
                {
                    member.insert("source".into(), serde_json::json!({"type": "integration"}));
                }
                member.insert(
                    "after".into(),
                    serde_json::to_value(
                        item_spec
                            .after
                            .iter()
                            .map(|id| &item_ids[id])
                            .collect::<Vec<_>>(),
                    )
                    .map_err(|error| error.to_string())?,
                );
            }
            if let Some(max_p) = &max_parallel {
                member.insert("max_parallel".into(), max_p.clone());
            }
            if let Some(routes) = panel_routes {
                let fields: Map<String, Value> = serde_json::from_str(&routes[index])
                    .map_err(|_| "invalid review panel route")?;
                if fields.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "route"
                            | "routes"
                            | "family_group"
                            | "distinct_from"
                            | "distinct_strength"
                            | "require_findings"
                            | "required_verdict"
                    )
                }) || fields.contains_key("route") == fields.contains_key("routes")
                {
                    return Err("invalid review panel route fields".into());
                }
                member.remove("family_group");
                member.extend(fields);
            }
            member.insert("id".into(), Value::String(item_ids[&item_spec.id].clone()));
            let mut child = self.lower_in(&Value::Object(member), &scoped, stack)?;
            append_item(&mut child, &item_spec.id);
            children.push(child);
        }
        let exports = default_exports(&children);
        boundary.insert("kind".into(), Value::String("composite".into()));
        boundary.insert("access".into(), Value::String("read_only".into()));
        let mut composite = Map::new();
        composite.insert("nodes".into(), Value::Array(children));
        composite.insert("exports".into(), Value::Array(exports));
        let explicit_minimum = min_ok.is_some();
        if let Some(min_ok) = min_ok {
            composite.insert("min_successful".into(), min_ok);
        } else if lens_panel {
            composite.insert(
                "min_successful".into(),
                Value::from(default_review_minimum(items.len())),
            );
        }
        if let Some(max_parallel) = max_parallel {
            composite.insert("max_parallel".into(), max_parallel.clone());
            boundary.insert("max_parallel".into(), max_parallel);
        }
        if let Some(floor) = coverage_floor {
            composite.insert("soft_review_coverage".into(), Value::Bool(true));
            if !explicit_minimum {
                composite.insert("min_successful".into(), Value::from(floor.minimum));
            }
            if floor.hard {
                composite.insert("hard_review_coverage".into(), Value::Bool(true));
                composite.insert(
                    "required_review_lenses".into(),
                    serde_json::to_value(floor.required_lenses)
                        .map_err(|_| "invalid review coverage floor")?,
                );
            }
        }
        if let Some(reduce_verdict) = reduce_verdict {
            composite.insert("reduce_verdict".into(), reduce_verdict);
        }
        boundary.insert("composite".into(), Value::Object(composite));
        self.finish(boundary, stack)
    }

    fn items(&self, over: &Value) -> Result<Vec<BatchItem>, String> {
        let items: Vec<BatchItem> = match over {
            Value::Array(values) => values
                .iter()
                .map(|value| match value {
                    Value::String(text) => Ok(BatchItemSpec {
                        id: text.clone(),
                        ..Default::default()
                    }),
                    Value::Number(number) => Ok(BatchItemSpec {
                        id: number.to_string(),
                        ..Default::default()
                    }),
                    Value::Object(fields) => {
                        for key in fields.keys() {
                            if !matches!(
                                key.as_str(),
                                "id"
                                    | "item"
                                    | "brief"
                                    | "brief_file"
                                    | "route"
                                    | "model"
                                    | "write_scope"
                                    | "after"
                                    | "with"
                                    | "plan"
                            ) {
                                return Err(format!("slice item has unknown field `{key}`"));
                            }
                        }
                        let id = if let Some(id_val) = fields.get("id") {
                            id_val.as_str().ok_or("slice id must be text")?.to_owned()
                        } else if let Some(item_val) = fields.get("item") {
                            item_val.as_str().ok_or("slice item must be text")?.to_owned()
                        } else {
                            return Err("slice table requires an `id`".into());
                        };
                        if id.trim().is_empty() || id.contains('\0') {
                            return Err("slice id must be non-empty text".into());
                        }
                        if fields.contains_key("brief") && fields.contains_key("brief_file") {
                            return Err(format!(
                                "item `{id}` cannot specify both `brief` and `brief_file`"
                            ));
                        }
                        let brief = if let Some(b) = fields.get("brief") {
                            Some(
                                b.as_str()
                                    .ok_or_else(|| format!("item `{id}` brief must be text"))?
                                    .to_owned(),
                            )
                        } else if let Some(bf) = fields.get("brief_file") {
                            let path = bf
                                .as_str()
                                .ok_or_else(|| format!("item `{id}` brief_file must be text"))?;
                            let content = std::fs::read_to_string(path).map_err(|error| {
                                format!("item `{id}` brief_file `{path}` could not be read: {error}")
                            })?;
                            if content.len() > 1024 * 1024 {
                                return Err(format!(
                                    "item `{id}` brief_file `{path}` exceeds byte limit"
                                ));
                            }
                            Some(content)
                        } else {
                            None
                        };
                        if fields.contains_key("route") && fields.contains_key("model") {
                            return Err(format!("item `{id}` cannot specify both `route` and `model`"));
                        }
                        let route = if let Some(r) = fields.get("route") {
                            match r {
                                Value::String(alias) => Some(serde_json::json!({ "alias": alias })),
                                Value::Object(_) => Some(r.clone()),
                                _ => {
                                    return Err(format!(
                                        "item `{id}` route must be an alias string or route table"
                                    ));
                                }
                            }
                        } else if let Some(m) = fields.get("model") {
                            let model_str = m
                                .as_str()
                                .ok_or_else(|| format!("item `{id}` model must be text"))?;
                            // The requested model travels as one full ADAPTER/ID,
                            // exactly as `--model` does: a model id may itself
                            // contain '/', so a relative spelling would lose
                            // its upstream group at route resolution.
                            let model = provenant_routing::ModelId::parse(model_str).map_err(|_| {
                                format!(
                                    "item `{id}` model must be in the form `adapter/model` (got `{model_str}`)"
                                )
                            })?;
                            Some(serde_json::json!({
                                "adapter": model.adapter(),
                                "model": model.as_str(),
                            }))
                        } else {
                            None
                        };
                        let write_scope = if let Some(ws) = fields.get("write_scope") {
                            let array = ws
                                .as_array()
                                .ok_or_else(|| format!("item `{id}` write_scope must be a list"))?;
                            let scopes: Result<Vec<String>, String> = array
                                .iter()
                                .map(|item| {
                                    item.as_str()
                                        .map(ToOwned::to_owned)
                                        .ok_or_else(|| format!("item `{id}` write_scope entries must be text"))
                                })
                                .collect();
                            Some(scopes?)
                        } else {
                            None
                        };
                        let after = if let Some(a) = fields.get("after") {
                            let array = a
                                .as_array()
                                .ok_or_else(|| format!("item `{id}` after must be a list"))?;
                            let deps: Result<Vec<String>, String> = array
                                .iter()
                                .map(|item| {
                                    item.as_str()
                                        .map(ToOwned::to_owned)
                                        .ok_or_else(|| format!("item `{id}` after entries must be text"))
                                })
                                .collect();
                            deps?
                        } else {
                            Vec::new()
                        };
                        let mut with_map = if let Some(w) = fields.get("with") {
                            w.as_object()
                                .ok_or_else(|| format!("item `{id}` with must be a table"))?
                                .clone()
                        } else {
                            Map::new()
                        };
                        if let Some(plan_val) = fields.get("plan") {
                            with_map.insert("plan".into(), plan_val.clone());
                        }
                        Ok(BatchItemSpec {
                            id,
                            brief,
                            route,
                            write_scope,
                            after,
                            with: with_map,
                        })
                    }
                    _ => Err("`over` items must be strings or item tables".into()),
                })
                .collect::<Result<Vec<_>, _>>()?,
            Value::String(text) => {
                let name = text
                    .strip_prefix('@')
                    .ok_or("`over` takes a list or a resolver named `@name`")?;
                self.resolvers
                    .get(name)
                    .ok_or_else(|| format!("resolver @{name} is not available at this launch"))?
                    .iter()
                    .map(|item| Ok(BatchItemSpec {
                        id: item.clone(),
                        ..Default::default()
                    }))
                    .collect::<Result<Vec<_>, String>>()?
            }
            _ => return Err("`over` takes a list or a resolver named `@name`".into()),
        };
        if items.is_empty() || items.len() > MAX_OVER_ITEMS {
            return Err(format!("`over` requires 1..={MAX_OVER_ITEMS} items"));
        }
        if items
            .iter()
            .any(|item| item.id.trim().is_empty() || item.id.contains('\0'))
        {
            return Err("`over` items must be non-empty text".into());
        }

        let mut seen_ids = BTreeSet::new();
        for item in &items {
            if !seen_ids.insert(&item.id) {
                return Err(format!("duplicate item id `{}` in `items`", item.id));
            }
        }

        let known_ids: BTreeSet<&str> = items.iter().map(|it| it.id.as_str()).collect();
        for item in &items {
            for dep in &item.after {
                if !known_ids.contains(dep.as_str()) {
                    return Err(format!(
                        "item `{}` in `after` refers to unknown item `{}`",
                        item.id, dep
                    ));
                }
            }
        }

        let mut state = BTreeMap::<&str, u8>::new();
        let adj: BTreeMap<&str, Vec<&str>> = items
            .iter()
            .map(|it| {
                (
                    it.id.as_str(),
                    it.after.iter().map(String::as_str).collect(),
                )
            })
            .collect();

        fn dfs<'a>(
            node: &'a str,
            adj: &BTreeMap<&'a str, Vec<&'a str>>,
            state: &mut BTreeMap<&'a str, u8>,
            path: &mut Vec<&'a str>,
        ) -> Result<(), String> {
            state.insert(node, 1);
            path.push(node);
            if let Some(deps) = adj.get(node) {
                for &dep in deps {
                    match state.get(dep).copied().unwrap_or(0) {
                        1 => {
                            let cycle_start = path.iter().position(|&n| n == dep).unwrap_or(0);
                            let mut cycle: Vec<&str> = path[cycle_start..].to_vec();
                            cycle.push(dep);
                            return Err(format!(
                                "dependency cycle in `after`: {}",
                                cycle.join(" -> ")
                            ));
                        }
                        0 => {
                            dfs(dep, adj, state, path)?;
                        }
                        _ => {}
                    }
                }
            }
            path.pop();
            state.insert(node, 2);
            Ok(())
        }

        let mut path = Vec::new();
        for item in &items {
            if state.get(item.id.as_str()).copied().unwrap_or(0) == 0 {
                dfs(item.id.as_str(), &adj, &mut state, &mut path)?;
            }
        }

        Ok(items)
    }

    fn lower_repeat(
        &self,
        mut node: Map<String, Value>,
        repeat: Value,
        stack: &mut Vec<String>,
    ) -> Result<Value, CompileError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Repeat {
            until: String,
            max_rounds: usize,
            #[serde(default)]
            previous_bindings: BTreeMap<String, String>,
            #[serde(default)]
            retry_on: Vec<String>,
            #[serde(default)]
            selected_publication: Option<String>,
            #[serde(default)]
            initial_publication: Option<String>,
            #[serde(default)]
            max_extension_rounds: Option<usize>,
            #[serde(default)]
            review_repair: bool,
        }
        let repeat: Repeat =
            serde_json::from_value(repeat).map_err(|error| format!("invalid repeat: {error}"))?;
        let review_repair = repeat.review_repair
            || node
                .get("use")
                .and_then(Value::as_str)
                .and_then(|name| self.library.resolve(name).ok())
                .is_some_and(|template| {
                    template.composite_behaviour == Some(CompositeBehaviour::Repair)
                });
        let mut boundary = Map::new();
        for key in [
            "id",
            "title",
            "after",
            "depends_on",
            "after_settled",
            "inputs",
            "skip_without_findings",
            "on_fail",
        ] {
            if let Some(value) = node.remove(key) {
                boundary.insert(key.into(), value);
            }
        }
        let id = boundary.get("id").cloned().unwrap_or(Value::Null);
        node.insert("id".into(), id);
        let lowered = self.lower_in(&Value::Object(node), &Map::new(), stack)?;
        let body = match lowered.pointer("/composite/nodes") {
            Some(Value::Array(members)) => members.clone(),
            _ => vec![lowered],
        };
        let mut spec = Map::new();
        spec.insert("body".into(), Value::Array(body));
        spec.insert("until".into(), Value::String(repeat.until));
        spec.insert("max_rounds".into(), repeat.max_rounds.into());
        if !repeat.previous_bindings.is_empty() {
            let bindings = repeat
                .previous_bindings
                .into_iter()
                .map(|(body_node, initial_node)| (body_node, Value::String(initial_node)))
                .collect();
            spec.insert("previous_bindings".into(), Value::Object(bindings));
        }
        if !repeat.retry_on.is_empty() {
            spec.insert(
                "retry_on".into(),
                Value::Array(repeat.retry_on.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(publication) = repeat.selected_publication {
            spec.insert("selected_publication".into(), Value::String(publication));
        }
        if let Some(publication) = repeat.initial_publication {
            spec.insert("initial_publication".into(), Value::String(publication));
        }
        if review_repair {
            if repeat.max_rounds == 0 {
                return Err("review repair cycles must be at least 1".into());
            }
            spec.insert("review_repair".into(), Value::Bool(true));
        }
        if let Some(rounds) = repeat.max_extension_rounds {
            spec.insert("max_extension_rounds".into(), rounds.into());
        }
        boundary.insert("kind".into(), Value::String("loop".into()));
        boundary.insert("access".into(), Value::String("read_only".into()));
        boundary.insert("loop".into(), Value::Object(spec));
        self.finish(boundary, stack)
    }

    fn instantiate(
        &self,
        name: &str,
        template: &Template,
        mut overrides: Map<String, Value>,
        parameters: &Map<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<Value, CompileError> {
        let stage = overrides
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        check_authored_fields(&template.node, stage, false, false)?;
        check_authored_fields(&overrides, stage, true, false)?;
        if template.is_composite() {
            if let Some(key) = ["prompt", "tier", "route", "routes"]
                .into_iter()
                .find(|key| overrides.contains_key(*key))
            {
                return Err(format!(
                    "node {} overrides {key}, but template {name} is a composite; set it on its nodes",
                    overrides
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("<unknown>")
                ).into());
            }
            let mut children = Vec::with_capacity(template.nodes.len());
            let review_coverage_floor =
                if template.composite_behaviour == Some(CompositeBehaviour::ReviewPanel) {
                    self.resolvers
                        .get("review-coverage-floor")
                        .and_then(|values| values.first())
                        .map(|value| serde_json::from_str::<ReviewCoverageFloor>(value))
                        .transpose()
                        .map_err(|_| "invalid review coverage floor")?
                } else {
                    None
                };
            for member in &template.nodes {
                children.push(self.lower_in(member, parameters, stack)?);
            }
            if let Some(policy) = template.pr_policy {
                for child in &mut children {
                    apply_pr_policy_default(child, Some(policy), None);
                }
            }
            if template.composite_behaviour == Some(CompositeBehaviour::ReviewPanel)
                && overrides.get("repair_panel") == Some(&Value::Bool(true))
            {
                // Findings are a completed review, not an unavailable reviewer.
                // The enclosing repair gate adjudicates the panel verdict.
                fn collect_findings(value: &mut Value) {
                    match value {
                        Value::Object(fields) => {
                            fields.remove("required_verdict");
                            for child in fields.values_mut() {
                                collect_findings(child);
                            }
                        }
                        Value::Array(items) => {
                            for child in items {
                                collect_findings(child);
                            }
                        }
                        _ => {}
                    }
                }
                for child in &mut children {
                    collect_findings(child);
                }
            }

            if template.composite_behaviour == Some(CompositeBehaviour::Repair)
                && parameters.get("writer").and_then(Value::as_str) == Some("")
            {
                // A standalone or integration repair has no PR writer to continue.
                if let Some(fix) = children.first_mut().and_then(Value::as_object_mut) {
                    fix.remove("continues");
                }
            }
            if template.composite_behaviour == Some(CompositeBehaviour::Repair)
                && let Some(branch) = parameters
                    .get("integration_branch")
                    .and_then(Value::as_str)
                    .filter(|branch| !branch.is_empty())
            {
                let fix = children
                    .first_mut()
                    .and_then(Value::as_object_mut)
                    .ok_or("repair behaviour requires a writer node")?;
                fix.insert(
                    "delivery".into(),
                    Value::String(format!("integrate:{branch}")),
                );
            }
            if template.composite_behaviour == Some(CompositeBehaviour::ReviewRepair) {
                // Bind a host-authored slice to the same literal write authority.
                // The read-only continuation planner cannot invent writer authority.
                let mut fix = children
                    .first()
                    .and_then(|node| node.pointer("/loop/body/0"))
                    .filter(|node| node.is_object())
                    .cloned()
                    .ok_or("review_repair behaviour requires a loop with a writer node")?;
                let continuation = children
                    .get_mut(2)
                    .and_then(Value::as_object_mut)
                    .ok_or("review_repair behaviour requires a continuation planner at node 3")?;
                let plan = continuation.entry("plan").or_insert(Value::Null);
                if plan.is_null() {
                    *plan = Value::Object(Map::new());
                }
                if !plan.is_object() {
                    return Err("review_repair continuation plan must be a table".into());
                }
                fix["id"] = Value::String("fix".into());
                fix.as_object_mut()
                    .ok_or("repair writer must be a node")?
                    .remove("inputs");
                // The principal supplies a new acceptance brief, not the
                // previous round's grouped fix items.
                fix.as_object_mut()
                    .ok_or("repair writer must be a node")?
                    .remove("repair_writer");
                fix["acceptance_checks"] = serde_json::json!([
                    "Meet the principal's acceptance evidence within the approved scope"
                ]);
                let prompt = fix
                    .as_object_mut()
                    .ok_or("repair writer must be a node")?
                    .remove("prompt");
                let access = fix
                    .as_object_mut()
                    .ok_or("repair writer must be a node")?
                    .remove("access");
                fix.as_object_mut()
                    .ok_or("repair writer must be a node")?
                    .remove("id");
                // Re-authoring a compiled writer must retain its provenance as
                // explicit metadata, rather than as unknown authored fields.
                preserve_compiled_metadata(&mut fix)?;
                children[2]["plan"]["max_nodes"] = serde_json::json!(32);
                children[2]["plan"]["patterns"] = serde_json::json!([{
                    "name": "repair-slice", "brief": prompt, "access": access, "node": fix
                }]);
                children[2]["plan"]["wire_exports"] = Value::Bool(true);
                let mut resolvers = self.resolvers.clone();
                let lenses = parameters
                    .get("lenses")
                    .and_then(Value::as_array)
                    .ok_or("repair lenses must be a list")?
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .ok_or("repair lens must be a string")
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                for lens in &lenses {
                    resolvers
                        .entry(format!("review-advice-{lens}"))
                        .or_insert_with(|| vec![String::new()]);
                }
                resolvers.insert("review-panel".into(), lenses);
                children[2]["plan"]["resolvers"] = serde_json::json!(resolvers);
            }
            let exports = if template.exports.is_empty() {
                default_exports(&children)
            } else {
                // An export may carry its own `when`, resolved like a node's.
                let mut kept = Vec::new();
                for mut export in serde_json::to_value(&template.exports)
                    .ok()
                    .and_then(|value| value.as_array().cloned())
                    .unwrap_or_default()
                {
                    if let Some(table) = export.as_object_mut().and_then(|map| map.remove("when")) {
                        let mut holder = Map::new();
                        holder.insert("id".into(), export["node"].clone());
                        holder.insert("when".into(), table);
                        self.resolve_when(&mut holder, parameters, stack)?;
                        let terms: Vec<WhenTerm> =
                            serde_json::from_value(holder.remove("when").unwrap_or(Value::Null))
                                .unwrap_or_default();
                        if !terms.iter().all(WhenTerm::holds) {
                            continue;
                        }
                    }
                    kept.push(export);
                }
                kept
            };
            let mut composite = Map::new();
            composite.insert("nodes".into(), Value::Array(children));
            composite.insert("exports".into(), Value::Array(exports));
            if let Some(floor) = review_coverage_floor {
                composite.insert("soft_review_coverage".into(), Value::Bool(true));
                composite.entry("min_successful").or_insert(Value::from(1));
                if floor.hard {
                    composite.insert("hard_review_coverage".into(), Value::Bool(true));
                    composite.insert(
                        "required_review_lenses".into(),
                        serde_json::to_value(floor.required_lenses)
                            .map_err(|_| "invalid review coverage floor")?,
                    );
                }
            }
            if let Some(min_ok) = overrides
                .remove("min_ok")
                .or_else(|| template.min_ok.map(Value::from))
            {
                composite.insert("min_successful".into(), min_ok);
            }
            if let Some(reduce) = overrides
                .remove("reduce_verdict")
                .or_else(|| template.reduce_verdict.map(Value::from))
            {
                composite.insert("reduce_verdict".into(), reduce);
            }
            let mut boundary = Map::new();
            boundary.insert("kind".into(), Value::String("composite".into()));
            boundary.insert("access".into(), Value::String("read_only".into()));
            boundary
                .entry(TEMPLATE_FIELD)
                .or_insert_with(|| Value::String(name.to_owned()));
            boundary.insert("composite".into(), Value::Object(composite));
            boundary.extend(overrides);
            return self.finish(boundary, stack);
        }
        if overrides.contains_key("min_ok") {
            return Err(format!(
                "min_ok applies to a composite or an `over` node, not leaf template {name}"
            )
            .into());
        }
        let mut leaf = Map::new();
        for (key, value) in &template.node {
            leaf.insert(key.clone(), interpolate(value, parameters)?);
        }
        check_authored_fields(&leaf, stage, false, false)?;
        if let Some(brief) = &template.brief {
            leaf.insert(
                "prompt".into(),
                interpolate(&Value::String(brief.clone()), parameters)?,
            );
        }
        if let Some(tier) = &template.tier {
            leaf.insert(
                "tier".into(),
                interpolate(&Value::String(tier.clone()), parameters)?,
            );
        }
        // A snapshotted node keeps the template it was compiled from.
        leaf.entry(TEMPLATE_FIELD)
            .or_insert_with(|| Value::String(name.to_owned()));
        leaf.insert(
            "access".into(),
            serde_json::to_value(template.access.unwrap_or(AccessMode::ReadOnly))
                .map_err(|error| error.to_string())?,
        );
        if let Some(kind) = template.kind {
            leaf.insert(
                "kind".into(),
                serde_json::to_value(kind).map_err(|error| error.to_string())?,
            );
        }
        if template.outputs.contains(&OutputKind::Findings) {
            leaf.insert("require_findings".into(), Value::Bool(true));
        }
        // A node's sole prompt spelling overrides the template default.
        if let Some(prompt) = overrides.remove("prompt") {
            leaf.insert("prompt".into(), prompt);
        }
        if overrides.contains_key("route") || overrides.contains_key("routes") {
            leaf.remove("tier");
        }
        merge_node_fields(&mut leaf, &overrides);
        if template.brief.is_some()
            && !leaf.contains_key("acceptance_checks")
            && let Some(brief) = leaf.get("prompt").cloned()
        {
            leaf.insert("acceptance_checks".into(), Value::Array(vec![brief]));
        }
        flatten_extensions(&mut leaf)?;
        if let Some(review) = template.review {
            review.apply(&mut leaf);
        }
        if let Some(policy) = template.pr_policy {
            let mut node = Value::Object(leaf);
            apply_pr_policy_default(&mut node, Some(policy), None);
            leaf = node.as_object().cloned().unwrap_or_default();
        }
        if template.is_implementation_template()
            && parameters.get("plan") == Some(&Value::Bool(true))
        {
            return self.plan_implementation(leaf, stack);
        }
        self.finish(leaf, stack)
    }

    /// Keep the implementation boundary and its exported writer outputs stable
    /// for delivery/review consumers. Only the unplanned leaf gains a planner.
    fn plan_implementation(
        &self,
        mut writer: Map<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<Value, CompileError> {
        let mut boundary = Map::new();
        for key in [
            "id",
            "title",
            "after",
            "depends_on",
            "after_settled",
            "inputs",
            "when",
            "source",
            "read_roots",
            "attachments",
        ] {
            if let Some(value) = writer.remove(key) {
                boundary.insert(key.into(), value);
            }
        }
        let brief = writer
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let scope = writer
            .get("write_scope")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]));
        let planner = self.lower_in(&serde_json::json!({
            "id": "plan", "use": "plan", "tier": "senior",
            "prompt": format!("Size and split this implementation brief before the writer starts. Return a plan artefact with bounded slices, their acceptance evidence, optional write-scope metadata and dependency order. The writer will implement those slices in order in the supplied worktree. Changed paths outside declared scope are reported at settlement. Declared write-scope metadata: {scope}.\n\n{brief}")
        }), &Map::new(), stack)?;
        writer.insert("id".into(), Value::String("writer".into()));
        writer.insert("after".into(), serde_json::json!(["plan"]));
        writer.insert(
            "inputs".into(),
            serde_json::json!([{"node":"plan", "outputs":["result"]}]),
        );
        // Export only what the writer leaf supplies: an explicitly read-only
        // implementation has no branch or commit to hand on.
        let outputs = if writer.get("access").and_then(Value::as_str) == Some("worktree_write") {
            serde_json::json!(["result", "branch", "commit"])
        } else {
            serde_json::json!(["result"])
        };
        boundary.insert("kind".into(), Value::String("composite".into()));
        boundary.insert("access".into(), Value::String("read_only".into()));
        boundary.insert(
            "composite".into(),
            serde_json::json!({
                "nodes": [planner, self.finish(writer, stack)?],
                "exports": [{"node":"writer", "outputs":outputs}]
            }),
        );
        self.finish(boundary, stack)
    }

    /// Normalise node spelling and lower nested members.
    fn finish(
        &self,
        mut node: Map<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<Value, CompileError> {
        for pointer in ["composite", "loop"] {
            let key = if pointer == "composite" {
                "nodes"
            } else {
                "body"
            };
            if let Some(members) = node
                .get_mut(pointer)
                .and_then(|spec| spec.get_mut(key))
                .and_then(Value::as_array_mut)
            {
                for member in members.iter_mut() {
                    if needs_lowering(member) {
                        *member = self.lower_in(member, &Map::new(), stack)?;
                    }
                }
            }
        }
        // A skipped composite skips everything inside it.
        if let Some(Value::Array(terms)) = node.get("when").cloned()
            && !terms.is_empty()
            && let Some(members) = node
                .get_mut("composite")
                .and_then(|spec| spec.get_mut("nodes"))
                .and_then(Value::as_array_mut)
        {
            for member in members {
                inherit_when(member, &terms);
            }
        }
        self.finish_shallow(node)
    }

    fn finish_shallow(&self, mut node: Map<String, Value>) -> Result<Value, CompileError> {
        flatten_extensions(&mut node)?;
        if let Some(after) = node.remove("after") {
            let after = after.as_array().ok_or("`after` must be a list")?;
            let depends = node
                .entry("depends_on")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or("depends_on must be a list")?;
            for parent in after {
                if !depends.contains(parent) {
                    depends.push(parent.clone());
                }
            }
        }
        if let Some(tier) = node.remove("tier") {
            if node.contains_key("route") || node.contains_key("routes") {
                return Err("a node sets either `tier` or `route`, not both".into());
            }
            let tier = tier.as_str().ok_or("`tier` must name a route alias")?;
            node.insert("route".into(), serde_json::json!({"alias": tier}));
        }
        Ok(Value::Object(node))
    }
}

/// Add a composite's conditions to a member and, in turn, to its own members.
fn inherit_when(member: &mut Value, terms: &[Value]) {
    let Some(fields) = member.as_object_mut() else {
        return;
    };
    let own = fields
        .entry("when")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(own) = own.as_array_mut() {
        for term in terms {
            if !own.contains(term) {
                own.push(term.clone());
            }
        }
    }
    if let Some(members) = fields
        .get_mut("composite")
        .and_then(|spec| spec.get_mut("nodes"))
        .and_then(Value::as_array_mut)
    {
        for member in members {
            inherit_when(member, terms);
        }
    }
}

/// Raw passthrough nodes (as presets lower them) stay byte-identical.
fn needs_lowering(node: &Value) -> bool {
    node.as_object().is_some_and(|object| {
        [
            "use",
            "over",
            "repeat",
            "after",
            "tier",
            "with",
            "extensions",
        ]
        .iter()
        .any(|key| object.contains_key(*key))
            // A resolved `when` is a list; only the authored table needs lowering.
            || object.get("when").is_some_and(|when| !when.is_array())
            || object
                .get("composite")
                .and_then(|spec| spec.get("nodes"))
                .and_then(Value::as_array)
                .is_some_and(|members| members.iter().any(needs_lowering))
            || object
                .get("loop")
                .and_then(|spec| spec.get("body"))
                .and_then(Value::as_array)
                .is_some_and(|members| members.iter().any(needs_lowering))
    })
}

/// Every member no sibling depends on exports its result, and its findings
/// when it is required to report them.
fn default_exports(children: &[Value]) -> Vec<Value> {
    let consumed: BTreeSet<&str> = children
        .iter()
        .flat_map(|child| {
            let depends = child
                .get("depends_on")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            let inputs = child
                .get("inputs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|input| input.get("node").and_then(Value::as_str));
            depends.chain(inputs).collect::<Vec<_>>()
        })
        .collect();
    children
        .iter()
        .filter_map(|child| child.get("id").and_then(Value::as_str))
        .filter(|id| !consumed.contains(id))
        .map(|id| {
            let findings = children
                .iter()
                .find(|child| child.get("id").and_then(Value::as_str) == Some(id))
                .is_some_and(|child| {
                    child.get("require_findings") == Some(&Value::Bool(true))
                        || child
                            .pointer("/composite/exports")
                            .and_then(Value::as_array)
                            .is_some_and(|exports| {
                                exports.iter().any(|export| {
                                    export.get("outputs").and_then(Value::as_array).is_some_and(
                                        |outputs| {
                                            outputs
                                                .iter()
                                                .any(|output| output.as_str() == Some("findings"))
                                        },
                                    )
                                })
                            })
                });
            let outputs = if findings {
                serde_json::json!(["result", "findings"])
            } else {
                serde_json::json!(["result"])
            };
            serde_json::json!({"node": id, "outputs": outputs})
        })
        .collect()
}

/// A node ID for one `over` item: path separators and dots become hyphens.
fn item_id(item: &str, taken: &mut BTreeSet<String>) -> String {
    let mut id = String::new();
    for character in item.chars() {
        let character = if character.is_ascii_alphanumeric() || character == '_' {
            character
        } else {
            '-'
        };
        if !(character == '-' && (id.is_empty() || id.ends_with('-'))) {
            id.push(character);
        }
        if id.len() >= 32 {
            break;
        }
    }
    let base = id.trim_end_matches('-').to_owned();
    let base = if base.is_empty() {
        "item".to_owned()
    } else {
        base
    };
    let mut candidate = base.clone();
    let mut suffix = 2;
    while !taken.insert(candidate.clone()) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    candidate
}

fn closed_read_roots(template: &Template, node: &Value) -> Result<(), String> {
    const REFUSED: &str = "template read roots must be a bare parameter over absolute paths";
    let Some(roots) = node.get("read_roots").and_then(Value::as_array) else {
        return Err(REFUSED.into());
    };
    for root in roots {
        let text = root.as_str().ok_or(REFUSED)?;
        if !text.contains("${") {
            continue;
        }
        let name = text
            .strip_prefix("${")
            .and_then(|rest| rest.strip_suffix('}'))
            .filter(|name| !name.contains(['$', '{', '}']))
            .ok_or(REFUSED)?;
        let parameter = template.parameters.get(name).ok_or(REFUSED)?;
        for value in &parameter.allowed {
            let path = std::path::Path::new(value.as_str().ok_or(REFUSED)?);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                || path.to_string_lossy().contains(['\0', '$'])
            {
                return Err(REFUSED.into());
            }
        }
    }
    Ok(())
}

pub(super) fn placeholders(value: &Value, names: &mut Vec<String>) -> Result<(), String> {
    match value {
        Value::String(text) => {
            let mut remaining = text.as_str();
            while let Some((_, rest)) = remaining.split_once("${") {
                let (name, after) = rest
                    .split_once('}')
                    .ok_or("unclosed template placeholder")?;
                names.push(name.to_owned());
                remaining = after;
            }
        }
        Value::Array(values) => {
            for value in values {
                placeholders(value, names)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                // Planner catalogues carry placeholders bound at run time.
                if key != "plan" {
                    placeholders(value, names)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn check_value(parameter: &TemplateParameter, value: &Value) -> Result<(), String> {
    let fits = match parameter.kind {
        ParameterKind::String => value.is_string(),
        ParameterKind::Integer => value.is_i64() || value.is_u64(),
        ParameterKind::Number => value.is_number(),
        ParameterKind::Boolean => value.is_boolean(),
        ParameterKind::List => value.is_array(),
        ParameterKind::Table => value.is_object(),
    };
    if !fits {
        return Err(format!("must be {}", parameter.kind.name()));
    }
    let size = match value {
        Value::Number(number) => number.as_f64(),
        Value::Array(list) => Some(list.len() as f64),
        Value::String(text) => Some(text.chars().count() as f64),
        _ => None,
    };
    let (min, max) = (
        parameter.min.as_ref().and_then(Value::as_f64),
        parameter.max.as_ref().and_then(Value::as_f64),
    );
    if let Some(size) = size {
        match (min, max) {
            (Some(min), Some(max)) if size < min || size > max => {
                return Err(format!("must be {min} to {max}"));
            }
            (Some(min), None) if size < min => return Err(format!("must be at least {min}")),
            (None, Some(max)) if size > max => return Err(format!("must be at most {max}")),
            _ => {}
        }
    }
    if !parameter.allowed.is_empty() && !parameter.allowed.contains(value) {
        return Err(format!(
            "must be one of {}, received {value}",
            Value::Array(parameter.allowed.clone())
        ));
    }
    Ok(())
}

// Composite members execute the work, so give each leaf its item too.
fn append_item(node: &mut Value, item: &str) {
    if let Some(prompt) = node
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::to_owned)
        && !prompt.contains(item)
    {
        node["prompt"] = Value::String(format!("{prompt}\n\nItem: {item}"));
    }
    for pointer in ["/composite/nodes", "/loop/body"] {
        if let Some(children) = node.pointer_mut(pointer).and_then(Value::as_array_mut) {
            for child in children {
                append_item(child, item);
            }
        }
    }
}

// Prose may describe placeholder syntax; substitute known bindings only.
fn interpolate_prose(value: &Value, parameters: &Map<String, Value>) -> Result<Value, String> {
    let Some(text) = value.as_str() else {
        return interpolate(value, parameters);
    };
    let mut rendered = text.to_owned();
    for name in parameters.keys() {
        let marker = format!("${{{name}}}");
        if rendered.contains(&marker) {
            let replacement = interpolate(&Value::String(marker.clone()), parameters)?;
            if let Some(replacement) = replacement.as_str() {
                rendered = rendered.replace(&marker, replacement);
                super::patch::warn_for_secrets("graph.template.rendered", &rendered);
            }
        }
    }
    Ok(Value::String(rendered))
}

/// Replace `${name}` placeholders. A string that is exactly one placeholder
/// takes the value's type, so a list parameter can fill a list field. An
/// unbound `${item}` is left for an enclosing `over` to fill.
pub(super) fn interpolate(value: &Value, parameters: &Map<String, Value>) -> Result<Value, String> {
    match value {
        Value::String(text) => {
            if let Some(name) = text
                .strip_prefix("${")
                .and_then(|rest| rest.strip_suffix('}'))
                && !name.contains(['{', '}'])
            {
                return match parameters.get(name) {
                    Some(value) => {
                        super::patch::warn_for_secrets(
                            "graph.template.parameter",
                            &value.to_string(),
                        );
                        Ok(value.clone())
                    }
                    None if name == ITEM => Ok(value.clone()),
                    None => Err(format!("unknown template parameter: {name}")),
                };
            }
            let mut remaining = text.as_str();
            let mut rendered = String::new();
            while let Some((before, rest)) = remaining.split_once("${") {
                rendered.push_str(before);
                let (name, after) = rest
                    .split_once('}')
                    .ok_or("unclosed template placeholder")?;
                match parameters.get(name) {
                    Some(Value::String(text)) => rendered.push_str(text),
                    Some(value @ (Value::Number(_) | Value::Bool(_))) => {
                        rendered.push_str(&value.to_string());
                    }
                    Some(_) => {
                        return Err(format!(
                            "template parameter {name} must be scalar when embedded in text"
                        ));
                    }
                    None if name == ITEM => rendered.push_str("${item}"),
                    None => return Err(format!("unknown template parameter: {name}")),
                }
                remaining = after;
            }
            rendered.push_str(remaining);
            if rendered != *text {
                super::patch::warn_for_secrets("graph.template.rendered", &rendered);
            }
            Ok(Value::String(rendered))
        }
        Value::Array(values) => values
            .iter()
            .map(|value| interpolate(value, parameters))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| Ok((key.clone(), interpolate(value, parameters)?)))
            .collect::<Result<Map<_, _>, String>>()
            .map(Value::Object),
        value => Ok(value.clone()),
    }
}
