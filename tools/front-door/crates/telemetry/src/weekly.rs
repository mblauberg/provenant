//! Run outcomes and tool failures by ISO week, over the two stores that keep
//! their rows after transcripts and attempt folders are gone.
//!
//! A week a store has no rows for is absent, never zero: nothing recorded and
//! nothing happened look the same from here.
use crate::{
    ingest, ledger,
    ledger::report::{By, key},
    signals::ToolTally,
};
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// Model and outcome pairs named per week, so a report stays bounded.
const TOP_FAILURES: usize = 3;

const SUCCEEDED: &str = "succeeded";

/// Attempts that ended one way, and the time they took.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Ended {
    pub attempts: u64,
    /// Start to finish, over the attempts that recorded a start.
    pub seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Failure {
    pub model: String,
    pub outcome: String,
    pub attempts: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Runs {
    pub attempts: u64,
    pub outcomes: BTreeMap<String, Ended>,
    pub settlement_classes: BTreeMap<String, u64>,
    /// Attempts whose row carries no settlement class.
    pub settlement_unrecorded: u64,
    /// Attempts with no recorded start, so no time.
    pub untimed: u64,
    /// The models that ended without success most, most first.
    pub top_failures: Vec<Failure>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Tools {
    pub results: u64,
    pub errors: u64,
    pub by_tool: BTreeMap<String, ToolTally>,
    /// Replies that followed tool results nothing counted, so totals are a lower bound.
    pub uncounted_replies: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Week {
    /// ISO week, such as `2026-W52`.
    pub week: String,
    /// Its Monday. Weeks run from 00:00 UTC.
    pub starts: Date,
    /// The week has not ended yet.
    pub partial: bool,
    /// Absent when the usage ledger has no row for the week.
    pub runs: Option<Runs>,
    /// Absent when ingest holds no reply for the week.
    pub tools: Option<Tools>,
}

impl Runs {
    /// All attempts, then those that ended without success.
    pub fn totals(&self) -> (Ended, Ended) {
        let (mut all, mut lost) = (Ended::default(), Ended::default());
        for (outcome, ended) in &self.outcomes {
            all.add(ended);
            if outcome != SUCCEEDED {
                lost.add(ended);
            }
        }
        (all, lost)
    }
}

impl Ended {
    fn add(&mut self, other: &Self) {
        self.attempts += other.attempts;
        self.seconds += other.seconds;
    }
}

impl Tools {
    /// Every reply that followed a tool result predates counting.
    pub fn not_counted(&self) -> bool {
        self.results == 0 && self.uncounted_replies > 0
    }
}

fn monday(at: Timestamp) -> Date {
    let day = at.to_zoned(TimeZone::UTC).date();
    day.saturating_sub(i64::from(day.weekday().to_monday_zero_offset()).days())
}

/// The first instant of the oldest of `weeks` ISO weeks ending with `now`'s.
pub fn since(now: Timestamp, weeks: u32) -> Option<Timestamp> {
    monday(now)
        .checked_sub(i64::from(weeks.saturating_sub(1)).weeks())
        .and_then(|day| day.to_zoned(TimeZone::UTC))
        .ok()
        .map(|start| start.timestamp())
}

fn runs(rows: &[&ledger::Row]) -> Runs {
    let mut runs = Runs::default();
    let mut failures = BTreeMap::<(String, &str), u64>::new();
    for row in rows {
        runs.attempts += 1;
        let ended = runs.outcomes.entry(row.outcome.clone()).or_default();
        ended.attempts += 1;
        match row.started {
            Some(started) => {
                let taken =
                    row.finished.as_timestamp().as_second() - started.as_timestamp().as_second();
                ended.seconds += u64::try_from(taken).unwrap_or(0);
            }
            None => runs.untimed += 1,
        }
        match &row.settlement_class {
            Some(class) => *runs.settlement_classes.entry(class.clone()).or_default() += 1,
            None => runs.settlement_unrecorded += 1,
        }
        if row.outcome != SUCCEEDED {
            let model = key(row, By::Model);
            *failures.entry((model, &row.outcome)).or_default() += 1;
        }
    }
    let mut failures: Vec<Failure> = failures
        .into_iter()
        .map(|((model, outcome), attempts)| Failure {
            model,
            outcome: outcome.to_owned(),
            attempts,
        })
        .collect();
    failures.sort_by_key(|failure| std::cmp::Reverse(failure.attempts));
    failures.truncate(TOP_FAILURES);
    runs.top_failures = failures;
    runs
}

fn tools(rows: &[&ingest::Row]) -> Tools {
    let mut tools = Tools::default();
    for row in rows {
        let Some(reply) = &row.reply else {
            tools.uncounted_replies += 1;
            continue;
        };
        tools.uncounted_replies += u64::from(reply.tool_results().is_none());
        for (tool, tally) in &reply.tools {
            tools.results += tally.results;
            tools.errors += tally.errors.values().sum::<u64>();
            tools.by_tool.entry(tool.clone()).or_default().add(tally);
        }
    }
    tools
}

/// One entry per week either store has rows for, oldest first. A reply copied
/// into a resumed session's transcript counts once, from its fullest copy.
pub fn weekly(attempts: &[ledger::Row], replies: &[ingest::Row], now: Timestamp) -> Vec<Week> {
    let mut unique = HashMap::<&str, &ingest::Row>::new();
    let counted = |row: &ingest::Row| row.reply.as_ref().and_then(|reply| reply.tool_results());
    for row in replies {
        let held = unique.entry(&row.message).or_insert(row);
        if counted(row) > counted(held) {
            *held = row;
        }
    }
    let mut weeks = BTreeMap::<Date, (Vec<&ledger::Row>, Vec<&ingest::Row>)>::new();
    for row in attempts {
        let week = weeks
            .entry(monday(row.finished.as_timestamp()))
            .or_default();
        week.0.push(row);
    }
    for row in unique.into_values() {
        if let Ok(at) = row.timestamp.parse::<Timestamp>() {
            weeks.entry(monday(at)).or_default().1.push(row);
        }
    }
    let current = monday(now);
    weeks
        .into_iter()
        .map(|(starts, (attempts, replies))| {
            let iso = starts.iso_week_date();
            Week {
                week: format!("{}-W{:02}", iso.year(), iso.week()),
                starts,
                partial: starts == current,
                runs: (!attempts.is_empty()).then(|| runs(&attempts)),
                tools: (!replies.is_empty()).then(|| tools(&replies)),
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "weekly/tests.rs"]
mod tests;
