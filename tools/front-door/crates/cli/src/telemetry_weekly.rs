//! `telemetry weekly`: run outcomes and tool failures by ISO week.
use crate::limits::SUMMARY_ROWS;
use crate::run::{Edge, Reply};
use crate::telemetry_args::TelemetryWeekly;
use crate::telemetry_value::{Output, io, read, reply, unrecognised};
use provenant_core::Clock;
use provenant_fabric_runtime::hosts::plain_text;
use provenant_telemetry::{
    ingest,
    weekly::{self, Runs, Tools, Week},
};
use serde_json::json;
use std::fmt::Write;

pub fn weekly(command: TelemetryWeekly, edge: &Edge<'_>) -> Reply {
    let mut rows = Vec::new();
    let mut reply = reply("telemetry weekly", inner(&command, edge, &mut rows));
    if !rows.is_empty() {
        let held_back = reply.human.lines().count().saturating_sub(rows.len());
        let headline = "without success, by ISO week (UTC):";
        reply.summary = Some(crate::Summary::bounded(headline, rows, held_back));
    }
    reply
}

/// Fills `rows` with one line per week, newest first, for the compact view.
fn inner(command: &TelemetryWeekly, edge: &Edge<'_>, rows: &mut Vec<String>) -> Output {
    let now = provenant_os::clock::SystemClock::new()
        .wall_now()
        .map_err(io)?
        .as_timestamp();
    let since = weekly::since(now, command.weeks).ok_or_else(|| io("week out of range"))?;
    let mut ledger = read(edge)?;
    ledger
        .rows
        .retain(|row| row.finished.as_timestamp() >= since);
    let filter = ingest::RowFilter {
        since: Some(since.as_second()),
        ..Default::default()
    };
    let replies = ingest::read_rows(edge.roots, &filter).map_err(io)?;
    let weeks = weekly::weekly(&ledger.rows, &replies, now);
    let mut human: String = weeks.iter().rev().map(block).collect();
    rows.extend(weeks.iter().rev().take(SUMMARY_ROWS).map(line));
    if weeks.is_empty() {
        human.push_str("nothing recorded in these weeks\n");
    }
    let mut data = json!({"since": since, "weeks": weeks});
    unrecognised(&ledger, &mut data, &mut human);
    Ok((data, human))
}

/// Replies without counts make the totals a lower bound.
fn at_least(tools: &Tools) -> &'static str {
    if tools.uncounted_replies > 0 {
        "at least "
    } else {
        ""
    }
}

fn line(week: &Week) -> String {
    let runs = week.runs.as_ref().map_or_else(
        || "no runs recorded".to_owned(),
        |runs| {
            let (all, lost) = runs.totals();
            format!(
                "{} of {} runs ({} of {})",
                lost.attempts,
                all.attempts,
                hours(lost.seconds),
                hours(all.seconds)
            )
        },
    );
    let tools = match &week.tools {
        None => "no tool results recorded".to_owned(),
        Some(tools) if tools.not_counted() => "tool results not counted".to_owned(),
        Some(tools) => format!(
            "{} of {}{} tool results",
            tools.errors,
            at_least(tools),
            tools.results
        ),
    };
    let partial = if week.partial { " so far" } else { "" };
    format!("{}{partial}: {runs}; {tools}", week.week)
}

/// `name count` pairs, largest first.
fn ranked<'a>(counts: impl Iterator<Item = (&'a String, u64)>) -> String {
    let mut counts: Vec<_> = counts.collect();
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    counts
        .iter()
        .map(|(name, count)| format!("{} {count}", plain_text(name, 64)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn hours(seconds: u64) -> String {
    format!("{}.{}h", seconds / 3600, seconds % 3600 / 360)
}

fn block(week: &Week) -> String {
    let partial = if week.partial { ", so far" } else { "" };
    let mut text = format!("{} (from {}{partial})\n", week.week, week.starts);
    match &week.runs {
        Some(runs) => runs_text(&mut text, runs),
        None => text.push_str("  runs: none recorded\n"),
    }
    match &week.tools {
        Some(tools) => tools_text(&mut text, tools),
        None => text.push_str("  tool results: none recorded\n"),
    }
    text
}

fn runs_text(text: &mut String, runs: &Runs) {
    let outcomes = ranked(runs.outcomes.iter().map(|(name, end)| (name, end.attempts)));
    let (all, lost) = runs.totals();
    let _ = writeln!(text, "  runs: {} ({outcomes})", runs.attempts);
    let _ = write!(
        text,
        "  time: {}, {} of it without success",
        hours(all.seconds),
        hours(lost.seconds)
    );
    if runs.untimed > 0 {
        let _ = write!(text, "; {} without a start time", runs.untimed);
    }
    text.push('\n');
    if !runs.settlement_classes.is_empty() {
        let classes = ranked(runs.settlement_classes.iter().map(|(name, n)| (name, *n)));
        let _ = writeln!(
            text,
            "  settled: {classes}; unrecorded {}",
            runs.settlement_unrecorded
        );
    }
    for failure in &runs.top_failures {
        let _ = writeln!(
            text,
            "  {}: {} {}",
            plain_text(&failure.model, 128),
            plain_text(&failure.outcome, 64),
            failure.attempts
        );
    }
}

fn tools_text(text: &mut String, tools: &Tools) {
    if tools.not_counted() {
        text.push_str("  tool results: not counted\n");
        return;
    }
    let bound = at_least(tools);
    let _ = writeln!(
        text,
        "  tool results: {bound}{}, {} failed",
        tools.results, tools.errors
    );
    for (tool, tally) in &tools.by_tool {
        if !tally.errors.is_empty() {
            let kinds = ranked(tally.errors.iter().map(|(kind, n)| (kind, *n)));
            let _ = writeln!(
                text,
                "    {}: {} results; {kinds}",
                plain_text(tool, 64),
                tally.results
            );
        }
    }
}
