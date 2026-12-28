use super::*;
use crate::ledger::{FORMAT, Tokens};
use provenant_core::{ProjectId, WallTime};
use provenant_records::{AccountIdentity, UsageSource};
use serde_json::json;

fn at(text: &str) -> Timestamp {
    text.parse().expect("timestamp")
}

fn wall(text: &str) -> WallTime {
    WallTime::from_micros(at(text).as_microsecond()).expect("in range")
}

fn run(attempt: &str, outcome: &str, started: Option<&str>, finished: &str) -> ledger::Row {
    ledger::Row {
        format: FORMAT.into(),
        source: UsageSource::SessionStore,
        project: ProjectId::from_bytes([1; 16]),
        graph: "graph".into(),
        node: "node".into(),
        attempt: attempt.into(),
        provider: Some("p".into()),
        model: Some("m".into()),
        effort: None,
        identity: AccountIdentity::unknown(),
        outcome: outcome.into(),
        settlement_class: None,
        started: started.map(wall),
        finished: wall(finished),
        tokens: Tokens::default(),
        cost: None,
        context_band: None,
        extra: Default::default(),
    }
}

fn reply(session: &str, message: &str, at: &str, reply: serde_json::Value) -> ingest::Row {
    serde_json::from_value(json!({
        "schema_version": ingest::ROW_SCHEMA_VERSION,
        "identity": AccountIdentity::unknown(),
        "provider": "claude", "model": "m",
        "uncached_input": 0, "cache_read": 0, "cache_write": 0, "cache_write_1h": 0, "output": 0,
        "timestamp": at, "session": session, "message": message, "source": "lane",
        "reply": reply,
    }))
    .expect("reply fixture")
}

fn counted(results: u64) -> serde_json::Value {
    json!({"recorded": ["tool_error"], "inferred": "tool_error", "compactions": 0,
        "tools": {"Read": {"results": results, "errors": {"missing_file": 1}}}})
}

fn before_counting() -> serde_json::Value {
    json!({"recorded": ["tool_result"], "inferred": "continuation", "compactions": 0})
}

#[test]
fn weeks_split_on_monday_utc_and_a_store_without_rows_is_absent() {
    let now = at("2027-01-05T12:00:00Z");
    let attempts = [
        run(
            "a",
            "succeeded",
            Some("2027-01-03T22:59:59Z"),
            "2027-01-03T23:59:59Z",
        ),
        run("b", "quota_limited", None, "2027-01-04T00:00:00Z"),
    ];
    let weeks = weekly(&attempts, &[], now);
    let names: Vec<_> = weeks.iter().map(|w| (w.week.as_str(), w.partial)).collect();
    assert_eq!(names, [("2026-W53", false), ("2027-W01", true)]);
    assert!(weeks.iter().all(|week| week.tools.is_none()));
    let (first, second) = (weeks[0].runs.as_ref(), weeks[1].runs.as_ref());
    let (first, second) = (first.expect("runs"), second.expect("runs"));
    assert_eq!(first.outcomes["succeeded"].seconds, 3600);
    assert_eq!((first.settlement_unrecorded, first.untimed), (1, 0));
    assert!(first.top_failures.is_empty());
    assert_eq!(
        (first.totals().0.attempts, first.totals().1.attempts),
        (1, 0)
    );
    assert_eq!(second.totals().1.attempts, 1);
    assert_eq!(second.untimed, 1);
    assert_eq!(second.top_failures[0].model, "m");
    assert!(weekly(&[], &[], now).is_empty());
    assert_eq!(since(now, 1), Some(at("2027-01-04T00:00:00Z")));
    assert_eq!(since(now, 2), Some(at("2026-12-28T00:00:00Z")));
}

#[test]
fn a_copied_reply_counts_once_and_older_rows_stay_uncounted() {
    let day = "2026-12-28T01:00:00Z";
    let replies = [
        reply("s1", "m1", day, before_counting()),
        reply("s2", "m1", day, counted(3)),
        reply("s3", "m1", day, counted(3)),
        reply("s1", "m2", day, before_counting()),
    ];
    let weeks = weekly(&[], &replies, at(day));
    assert!(weeks[0].runs.is_none());
    let tools = weeks[0].tools.as_ref().expect("tools");
    assert_eq!((tools.results, tools.errors), (3, 1));
    assert_eq!(tools.uncounted_replies, 1);
    assert_eq!(tools.by_tool["Read"].errors["missing_file"], 1);
}
