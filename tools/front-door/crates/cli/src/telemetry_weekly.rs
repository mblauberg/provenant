//! `telemetry weekly`: run outcomes and tool failures by ISO week.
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
    reply("telemetry weekly", inner(&command, edge))
}

fn inner(command: &TelemetryWeekly, edge: &Edge<'_>) -> Output {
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
    if weeks.is_empty() {
        human.push_str("nothing recorded in these weeks\n");
    }
    let mut data = json!({"since": since, "weeks": weeks});
    unrecognised(&ledger, &mut data, &mut human);
    Ok((data, human))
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
    let (mut spent, mut lost) = (0, 0);
    for (name, end) in &runs.outcomes {
        spent += end.seconds;
        lost += if name == "succeeded" { 0 } else { end.seconds };
    }
    let _ = writeln!(text, "  runs: {} ({outcomes})", runs.attempts);
    let _ = write!(
        text,
        "  time: {}, {} of it without success",
        hours(spent),
        hours(lost)
    );
    if runs.untimed > 0 {
        let _ = write!(text, "; {} runs have no start time", runs.untimed);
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
            plain_text(&failure.route, 128),
            plain_text(&failure.outcome, 64),
            failure.attempts
        );
    }
}

fn tools_text(text: &mut String, tools: &Tools) {
    if tools.results == 0 && tools.uncounted_replies > 0 {
        text.push_str("  tool results: not counted\n");
        return;
    }
    let bound = if tools.uncounted_replies > 0 {
        "at least "
    } else {
        ""
    };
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
