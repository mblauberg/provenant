//! Text-free observations and explicitly inferred reply labels.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    UserDirection,
    UserStatusRequest,
    LaneNotification,
    CiNotification,
    ToolError,
    ProvenantCliError,
    Continuation,
    Mixed,
    #[default]
    Unknown,
}

/// Observed structural events, never the content that caused the label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    UserMessage,
    ToolResult,
    ToolError,
    ProvenantCliError,
    LaneNotification,
    CiNotification,
    Continuation,
    Compaction,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyContext {
    pub recorded: Vec<Event>,
    /// A label derived from recorded structural events; not a recorded cause.
    pub inferred: Trigger,
    pub compactions: u64,
    #[serde(default)]
    pub unknown_evidence: bool,
    /// Tool results since the previous reply, by [`tool_label`]. Empty beside a
    /// recorded tool event means the row predates counting, not that none ran.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolTally>,
    #[serde(default, flatten)]
    pub extra: provenant_records::ExtraFields,
}

/// Results one tool returned, and the errors among them by [`error_kind`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTally {
    pub results: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub errors: BTreeMap<String, u64>,
    #[serde(default, flatten)]
    pub extra: provenant_records::ExtraFields,
}

impl ToolTally {
    pub fn add(&mut self, other: &Self) {
        self.results = self.results.saturating_add(other.results);
        for (kind, count) in &other.errors {
            let held = self.errors.entry(kind.clone()).or_default();
            *held = held.saturating_add(*count);
        }
    }
}

/// Tool-use IDs awaiting a result, with the label each result counts under.
pub(crate) type OpenCalls = BTreeMap<String, String>;

/// Past this many unanswered calls all are forgotten; a late result then
/// counts as `unattributed`.
const MAX_OPEN_CALLS: usize = 256;

/// Tools Claude Code ships. Any other name can identify a private server or
/// project, so it is counted as `other` and never stored.
const BUILT_IN_TOOLS: &[&str] = &[
    "Agent",
    "AskUserQuestion",
    "Bash",
    "Edit",
    "Glob",
    "Grep",
    "Monitor",
    "MultiEdit",
    "NotebookEdit",
    "Poll",
    "REPL",
    "Read",
    "SendMessage",
    "Skill",
    "Task",
    "TaskStop",
    "TodoWrite",
    "ToolSearch",
    "WebFetch",
    "WebSearch",
    "Write",
];

fn tool_label(name: &str) -> &'static str {
    BUILT_IN_TOOLS
        .iter()
        .find(|known| **known == name)
        .copied()
        .unwrap_or("other")
}

/// Only identifier characters: the cursor keeps the ID, so nothing that could
/// spell a path or a sentence is accepted.
fn opaque(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Note each tool call in an assistant message, so its result can be labelled.
fn remember_calls(content: &serde_json::Value, calls: &mut OpenCalls) {
    let parts = content.as_array().into_iter().flatten();
    for part in parts.filter(|part| part["type"] == "tool_use") {
        let (Some(id), Some(name)) = (part["id"].as_str(), part["name"].as_str()) else {
            continue;
        };
        if opaque(id) {
            if calls.len() >= MAX_OPEN_CALLS {
                calls.clear();
            }
            calls.insert(id.to_owned(), tool_label(name).to_owned());
        }
    }
}

/// Classify a failed result from its opening text, read transiently. The label
/// is from this closed list and is an inference, not a provider's error code.
fn error_kind(content: &serde_json::Value) -> &'static str {
    let text = content
        .as_str()
        .or_else(|| {
            content
                .as_array()?
                .iter()
                .find_map(|part| part["text"].as_str())
        })
        .unwrap_or_default();
    let text: String = text.chars().take(1024).collect();
    let text = text.to_ascii_lowercase();
    let says = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if text.starts_with("exit code") {
        // A command's own output follows, so only shell wording is read here.
        return if says(&["no matches found"]) {
            "unmatched_glob"
        } else if says(&["command timed out"]) {
            "timeout"
        } else {
            "command_failed"
        };
    }
    if says(&["timed out"]) {
        "timeout"
    } else if says(&["has not been read yet", "modified since read"]) {
        "stale_read"
    } else if says(&["string to replace"]) {
        "edit_mismatch"
    } else if says(&["does not exist", "no such file"]) {
        "missing_file"
    } else if says(&["doesn't want to proceed", "permission", "denied"]) {
        "refused"
    } else {
        "other"
    }
}

impl ReplyContext {
    /// Tool results counted for this reply, or `None` when results were
    /// recorded before counting began.
    pub fn tool_results(&self) -> Option<u64> {
        let counted = self.tools.values().map(|tally| tally.results).sum();
        let seen = self
            .recorded
            .iter()
            .any(|event| matches!(event, Event::ToolResult | Event::ToolError));
        (counted > 0 || !seen).then_some(counted)
    }

    pub(crate) fn observe(&mut self, event: Event) {
        if event == Event::Compaction {
            self.compactions = self.compactions.saturating_add(1);
        }
        if !self.recorded.contains(&event) {
            self.recorded.push(event);
        }
        let label = match event {
            Event::UserMessage => Trigger::UserDirection,
            Event::ToolResult => Trigger::Continuation,
            Event::ToolError => Trigger::ToolError,
            Event::ProvenantCliError => Trigger::ProvenantCliError,
            Event::LaneNotification => Trigger::LaneNotification,
            Event::CiNotification => Trigger::CiNotification,
            Event::Continuation | Event::Compaction => Trigger::Continuation,
        };
        self.infer(label);
    }

    fn infer(&mut self, label: Trigger) {
        if label == Trigger::Unknown {
            self.unknown_evidence = true;
            if self.inferred != Trigger::Unknown {
                self.inferred = Trigger::Mixed;
            }
            return;
        }
        if self.unknown_evidence {
            self.inferred = Trigger::Mixed;
            return;
        }
        self.inferred = match self.inferred {
            Trigger::Unknown => label,
            previous if previous == label => previous,
            _ => Trigger::Mixed,
        };
    }

    /// Inspect native Claude event structure transiently. Only enums/counts leave
    /// this function. Unrecognised system records do not invent a trigger.
    pub(crate) fn observe_native(&mut self, value: &serde_json::Value, calls: &mut OpenCalls) {
        match value["type"].as_str() {
            Some("assistant") => remember_calls(&value["message"]["content"], calls),
            Some("user") => {
                let content = &value["message"]["content"];
                if let Some(text) = content.as_str() {
                    self.observe_text(text);
                }
                if let Some(parts) = content.as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("text") => {
                                if let Some(text) = part["text"].as_str() {
                                    self.observe_text(text);
                                }
                            }
                            Some("tool_result") => self.observe_result(part, calls),
                            _ => {}
                        }
                    }
                }
            }
            Some("system") => match value["subtype"].as_str() {
                Some("compact_boundary") => self.observe(Event::Compaction),
                Some("lane_notification") => self.observe(Event::LaneNotification),
                Some("ci_notification") => self.observe(Event::CiNotification),
                Some("provenant_cli_error") => self.observe(Event::ProvenantCliError),
                Some("continuation") => self.observe(Event::Continuation),
                _ => {}
            },
            _ => {}
        }
    }

    fn observe_result(&mut self, part: &serde_json::Value, calls: &mut OpenCalls) {
        let failed = part["is_error"] == true;
        let tool = part["tool_use_id"]
            .as_str()
            .and_then(|id| calls.remove(id))
            .unwrap_or_else(|| crate::ledger::report::GAP.to_owned());
        // A reply resumed from a cursor that predates counting stays uncounted:
        // a count of its later results alone would read as complete.
        if self.tool_results().is_some() {
            let tally = self.tools.entry(tool).or_default();
            tally.results += 1;
            if failed {
                *tally
                    .errors
                    .entry(error_kind(&part["content"]).to_owned())
                    .or_default() += 1;
            }
        }
        let event = if failed {
            Event::ToolError
        } else {
            Event::ToolResult
        };
        // Recognise the Provenant JSON command envelope transiently. This is
        // inference from a tool's output, not a recorded CLI-error event.
        let cli_error = part["content"]
            .as_str()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .is_some_and(|value| {
                value["schema_version"] == 1
                    && value["command"].is_string()
                    && value.get("data").is_some()
                    && value["error"]["code"].is_string()
                    && matches!(
                        value["status"].as_str(),
                        Some(
                            "failed" | "refused" | "invalid" | "error" | "unavailable" | "timeout"
                        )
                    )
            });
        if cli_error {
            if !self.recorded.contains(&event) {
                self.recorded.push(event);
            }
            self.infer(Trigger::ProvenantCliError);
        } else {
            self.observe(event);
        }
    }

    fn observe_text(&mut self, text: &str) {
        // A deliberately narrow lexical inference, kept separate from the raw
        // event. Questions outside this set remain ordinary user messages.
        let status = matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "status?"
                | "status"
                | "what is the status?"
                | "what's the status?"
                | "any update?"
                | "any updates?"
        );
        if !self.recorded.contains(&Event::UserMessage) {
            self.recorded.push(Event::UserMessage);
        }
        let trimmed = text.trim();
        let label = if trimmed.starts_with("<task-notification>") {
            Trigger::LaneNotification
        } else if trimmed.starts_with("<ci-notification>") {
            Trigger::CiNotification
        } else if trimmed.starts_with('<') {
            Trigger::Unknown
        } else if status {
            Trigger::UserStatusRequest
        } else {
            Trigger::UserDirection
        };
        self.infer(label);
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Thinking {
    pub replies: u64,
    pub reasoning_known: u64,
    pub reasoning_unknown: u64,
    /// Provider-reported reasoning tokens, never output or effort proxies.
    pub reasoning_tokens: u64,
    pub output_tokens_proxy: u64,
    pub compactions: u64,
}

/// Aggregate all replies, including the unknown trigger/reasoning denominators.
pub fn thinking(rows: &[crate::ingest::Row]) -> BTreeMap<Trigger, Thinking> {
    let mut groups = BTreeMap::<Trigger, Thinking>::new();
    for row in rows {
        let trigger = row
            .reply
            .as_ref()
            .map_or(Trigger::Unknown, |reply| reply.inferred);
        let group = groups.entry(trigger).or_default();
        group.replies += 1;
        group.output_tokens_proxy = group.output_tokens_proxy.saturating_add(row.output);
        group.compactions += row.reply.as_ref().map_or(0, |reply| reply.compactions);
        if let Some(tokens) = row.reasoning_tokens {
            group.reasoning_known += 1;
            group.reasoning_tokens = group.reasoning_tokens.saturating_add(tokens);
        } else {
            group.reasoning_unknown += 1;
        }
    }
    groups
}
