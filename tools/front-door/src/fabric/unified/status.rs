//! Status row rendering, ranking, summaries and suggested next steps.
use serde_json::{Value, json};

/// Why the status read suggests its one command, from the row the owner
/// already selected. A copied command is only useful when the reader knows the
/// state that made it the next step.
fn status_step_why(row: &Value) -> &'static str {
    match row["state"].as_str() {
        Some("failed" | "blocked" | "unresolved" | "unreadable") => "the graph failed",
        Some("paused") => "the graph needs input",
        Some("cancelled") => "the graph was cancelled",
        Some("complete" | "succeeded" | "terminal")
            if row["outcome"]
                .as_str()
                .is_some_and(|outcome| outcome != "succeeded") =>
        {
            "the graph did not succeed"
        }
        Some("complete" | "succeeded" | "terminal") => "the graph is complete",
        Some("pending" | "running" | "starting") => "the graph is still running",
        _ => "the graph needs attention",
    }
}

/// The one suggested command a graph status read offers, as a typed step. The
/// row projection already owns the command text; this only turns it into the
/// value the JSON envelope carries and the edge renders once.
pub(crate) fn graph_status_next(
    rows: &[Value],
) -> Option<provenant_records::command_result::NextStep> {
    let priority = |row: &&Value| match row["state"].as_str() {
        Some("failed" | "blocked" | "paused" | "unresolved" | "unreadable") => 0,
        Some("complete" | "succeeded" | "terminal")
            if row["outcome"]
                .as_str()
                .is_some_and(|outcome| outcome != "succeeded") =>
        {
            1
        }
        Some("pending" | "running" | "starting") => 2,
        _ => 3,
    };
    let graphs: Vec<_> = rows.iter().filter(|row| row["kind"] == "graph").collect();
    let nodes: Vec<_> = rows.iter().filter(|row| row["kind"] == "node").collect();
    let lines: Vec<_> = if nodes.is_empty() {
        rows.iter().filter(|row| row["kind"] == "attempt").collect()
    } else {
        nodes
    };
    let chosen = graphs
        .iter()
        .copied()
        .chain(lines.iter().copied())
        .min_by_key(|row| priority(row));
    let command = chosen.map(|row| plain(&row["next"])).unwrap_or_default();
    let why = chosen.map(status_step_why).unwrap_or_default();
    (!command.is_empty()).then(|| {
        if chosen.is_some_and(|row| row["reason"].as_str() == Some(command.as_str()))
            || command == "inspect the launch receipt before retrying"
        {
            provenant_records::command_result::NextStep::condition(command)
        } else {
            provenant_records::command_result::NextStep::from_command(&command, why)
        }
    })
}

pub(super) fn plain(value: &Value) -> String {
    provenant_fabric_runtime::hosts::plain_text(value.as_str().unwrap_or(""), 1024)
}

/// Peer text sanitised but not abbreviated. Row builders keep whole facts;
/// only the compact renderer imposes `SUMMARY_ROW_BYTES`.
pub(super) fn whole_text(text: &str) -> String {
    provenant_fabric_runtime::hosts::plain_text(text, usize::MAX)
}

/// Whether an attempt row is settled. Lane projections carry `finished_at` for
/// every terminal attempt; graph rows carry a terminal state. Everything else
/// — pending, running, starting, settling and the liveness-overridden
/// unattended/unknown states — is still worth a liveness line: a dead writer is
/// exactly the case where the last-event time matters most.
fn settled_attempt(attempt: &Value) -> bool {
    if !attempt["finished_at"].is_null() {
        return true;
    }
    matches!(
        attempt["state"].as_str(),
        Some(
            "succeeded"
                | "complete"
                | "terminal"
                | "failed"
                | "blocked"
                | "skipped"
                | "unreadable"
                | "unresolved"
        )
    )
}

/// One bounded detail line for an unsettled attempt in `status --full`: its
/// newest observed event, host-local attempt directory, masked current child
/// command and known wait reason. Absent observations are simply omitted, never
/// guessed.
pub(super) fn liveness_detail(attempt: &Value) -> String {
    if settled_attempt(attempt) {
        return String::new();
    }
    let mut parts = Vec::new();
    if attempt["last_event_at"].is_string() {
        let time = plain(&attempt["last_event_at"]);
        let source = plain(&attempt["last_event_source"]);
        if source.is_empty() {
            parts.push(format!("last event {time}"));
        } else {
            parts.push(format!("last event {time} ({source})"));
        }
    }
    if let Ok(path) = serde_json::from_value::<provenant_records::StructuredPathWire>(
        attempt["attempt_directory"].clone(),
    )
    .and_then(|path| {
        path.to_path_buf()
            .map_err(|_| serde_json::Error::io(std::io::Error::other("host-only path")))
    }) {
        parts.push(format!(
            "attempt {}",
            plain(&json!(path.display().to_string()))
        ));
    }
    if attempt["child_command"].is_string() {
        parts.push(format!("command {}", plain(&attempt["child_command"])));
    }
    if attempt["waiting_for"].is_string() {
        parts.push(format!("wait {}", plain(&attempt["waiting_for"])));
    }
    if parts.is_empty() {
        return String::new();
    }
    let line = format!("  live: {}", parts.join("; "));
    format!(
        "{}\n",
        provenant_cli::bounded_text(&line, provenant_cli::limits::SUMMARY_ROW_BYTES * 2)
    )
}

/// The model an attempt row ran on, as `PROVIDER/MODEL`, or `-` when unknown.
pub(super) fn row_model(row: &Value) -> String {
    ["observed_route", "applied_route"]
        .iter()
        .find_map(|field| {
            let route = &row[*field];
            let model = route["model"].as_str()?;
            Some(match route["provider"].as_str() {
                Some(provider) if !model.starts_with(&format!("{provider}/")) => {
                    format!("{provider}/{model}")
                }
                _ => model.to_owned(),
            })
        })
        .unwrap_or_else(|| "-".into())
}

/// One status line, `NAME STATE [MODEL]`, naming a stop or failure cause and
/// its note when there is one. The whole line is returned; the compact renderer
/// bounds it with `SUMMARY_ROW_BYTES`, while `--full` prints it whole.
pub(crate) fn status_line(name: &str, row: &Value, model: Option<&str>) -> String {
    let mut line = format!("{name} {}", plain(&row["state"]));
    if let Some(model) = model
        && (model != "-" || row["state"] != "waiting")
    {
        line.push(' ');
        line.push_str(model);
    }
    if !row["cause_code"].is_null() {
        line.push_str(&format!(" cause={}", plain(&row["cause_code"])));
    }
    let note = if row["reason"].is_null() {
        &row["waiting_for"]
    } else {
        &row["reason"]
    };
    if !note.is_null() {
        line.push_str(&format!(": {}", whole_text(note.as_str().unwrap_or(""))));
    }
    if let Some(work) = row.get("stop_work").filter(|value| !value.is_null()) {
        let head = work["head"].as_str().unwrap_or("unknown");
        let ahead = work["ahead"].as_u64();
        let push = work["push"] == "pushed";
        if let Some(ahead) = ahead.filter(|count| *count > 0) {
            line.push_str(&format!(
                " | {ahead} commits {} at {head}",
                if push { "pushed" } else { "unpushed" }
            ));
        } else if push && ahead.is_none() {
            line.push_str(&format!(" | committed work pushed at {head}"));
        }
        if let Some(dirty) = work["dirty_paths"].as_u64().filter(|count| *count > 0) {
            line.push_str(&format!(" | {dirty} dirty paths left uncommitted"));
        }
    }
    line.push('\n');
    append_status_warnings(&mut line, row);
    line
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StateRank {
    Failed = 0,
    Blocked = 1,
    Attention = 2,
    Live = 3,
    Done = 4,
    Other = 5,
}

impl StateRank {
    pub(crate) fn of(state: &str) -> Self {
        match state {
            "failed" | "unreadable" | "unresolved" => Self::Failed,
            "blocked" => Self::Blocked,
            "paused" | "input_required" | "refused" | "attention" => Self::Attention,
            "running" | "starting" | "pending" | "launched" => Self::Live,
            "succeeded" | "complete" => Self::Done,
            _ => Self::Other,
        }
    }

    pub(crate) fn needs_attention(self) -> bool {
        matches!(self, Self::Failed | Self::Blocked | Self::Attention)
    }

    pub(crate) fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }
}

pub(super) fn ranked_tally<'a, I: Iterator<Item = &'a str>>(states: I) -> String {
    let mut counts_map = std::collections::BTreeMap::<&'a str, usize>::new();
    for state in states {
        *counts_map.entry(state).or_default() += 1;
    }
    let mut counts_vec: Vec<(&'a str, usize)> = counts_map.into_iter().collect();
    counts_vec.sort_by_key(|(s, _)| StateRank::of(s));
    provenant_cli::Summary::tally(&counts_vec)
}

pub(crate) fn status_summary(rows: &[Value]) -> provenant_cli::Summary {
    let nodes: Vec<_> = rows.iter().filter(|row| row["kind"] == "node").collect();
    let lines: Vec<(&Value, Option<&Value>)> = if nodes.is_empty() {
        rows.iter()
            .filter(|row| row["kind"] == "attempt")
            .map(|row| (row, Some(row)))
            .collect()
    } else {
        nodes
            .iter()
            .map(|node| {
                let newest = rows.iter().rfind(|row| {
                    row["kind"] == "attempt"
                        && row["graph_id"] == node["graph_id"]
                        && row["node_id"] == node["node_id"]
                });
                (*node, newest)
            })
            .collect()
    };

    let tally = ranked_tally(lines.iter().map(|(node, attempt)| {
        super::super::graph_status::lane_state(
            node["state"].as_str().unwrap_or("unknown"),
            attempt.and_then(|attempt| attempt["state"].as_str()),
            attempt
                .and_then(|attempt| attempt["presence"].as_str())
                .or_else(|| node["presence"].as_str()),
        )
    }));
    let headline = if tally.is_empty() {
        "no rows".to_string()
    } else {
        tally
    };

    let is_live = |node: &Value, attempt: Option<&Value>| -> bool {
        let state = super::super::graph_status::lane_state(
            node["state"].as_str().unwrap_or(""),
            attempt.and_then(|attempt| attempt["state"].as_str()),
            attempt
                .and_then(|attempt| attempt["presence"].as_str())
                .or_else(|| node["presence"].as_str()),
        );
        StateRank::of(state).is_live()
    };

    let digests = super::super::graph_status::node_digests(rows);
    let format_row = |node: &Value, attempt: Option<&Value>| -> String {
        if let Some(digest) = digests.iter().find(|d| json!(d.key) == node["work_key"]) {
            digest.line.trim_end().to_string()
        } else {
            let name = attempt.map_or_else(|| plain(&node["id"]), |att| plain(&att["id"]));
            let model = attempt.map_or_else(|| "-".to_owned(), row_model);
            status_line(&name, node, Some(&model))
                .trim_end()
                .to_string()
        }
    };

    let mut summary_rows = Vec::new();
    let mut shown_indices = std::collections::BTreeSet::new();

    // 1) Every failed, attention or blocked row in full
    for (i, (node, attempt)) in lines.iter().enumerate() {
        if super::super::graph_status::needs_attention(node, *attempt) {
            summary_rows.push(format_row(node, *attempt));
            shown_indices.insert(i);
        }
    }

    // 2) Then live rows up to the cap
    let live_cap = provenant_cli::limits::SUMMARY_ROWS;
    let live_slots = live_cap.saturating_sub(summary_rows.len());
    if live_slots > 0 {
        let mut added = 0;
        for (i, (node, attempt)) in lines.iter().enumerate() {
            if !shown_indices.contains(&i) && is_live(node, *attempt) {
                summary_rows.push(format_row(node, *attempt));
                shown_indices.insert(i);
                added += 1;
                if added >= live_slots {
                    break;
                }
            }
        }
    }

    let omitted = lines.len().saturating_sub(shown_indices.len());

    provenant_cli::Summary::bounded(headline, summary_rows, omitted)
}

pub(super) fn append_status_warnings(line: &mut String, row: &Value) {
    if let Some(warnings) = row["warnings"].as_array() {
        for warning in warnings
            .iter()
            .filter_map(|warning| warning["message"].as_str())
        {
            line.push_str(&format!(
                "  warning: {}\n",
                provenant_cli::bounded_text(warning, 2048)
            ));
        }
    }
}

pub(super) fn mark_unreadable_attempt(
    row: &mut Value,
    attempt: &str,
    error: &provenant_records::DecodeError,
) {
    row["state"] = json!("unreadable");
    row["reason"] = json!(format!(
        "run store record for attempt {attempt}: decode error: {error}"
    ));
}
