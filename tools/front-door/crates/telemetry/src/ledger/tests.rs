use super::*;
use crate::{
    BillingKind, ConfiguredModel, ConfiguredPrices, Rates, Window, stats, validate_prices,
};
use provenant_core::{AttemptId, ProjectId};
use provenant_os::clock::SystemClock;
use provenant_records::{RouteFact, Usage, UsageSource, WorkKey, run::Outcome};
use std::path::PathBuf;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DAY: i64 = 86_400_000_000;

fn state() -> Result<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::tempdir()?;
    let state = std::fs::canonicalize(temp.path())?.join("state");
    provenant_os::fixture::private_state_dir(&state)?;
    Ok((temp, state))
}

fn prices() -> Result<PriceTable> {
    let model = |model: &str, rate: u64| ConfiguredModel {
        provider: "p".into(),
        model: model.into(),
        sources: vec!["recorded test rates".into()],
        billing: BillingKind::Api,
        zero_rate_verified: false,
        effective_from: None,
        effective_to: None,
        openrouter_id: None,
        litellm_id: None,
        rates: Rates {
            uncached_input: Some(rate),
            cache_read: Some(rate / 10),
            cache_write: Some(rate),
            output_excluding_reasoning: Some(rate * 5),
        },
    };
    Ok(validate_prices(&ConfiguredPrices {
        schema_version: 1,
        id: "ledger-test-prices".into(),
        reviewed_at: "2026-10-22".into(),
        units: "usd_microdollars_per_million_tokens".into(),
        max_review_age_days: None,
        discrepancy_threshold_bps: None,
        models: vec![model("m", 3_000_000), model("n", 1_234_567)],
    })?)
}

/// A terminal attempt that ended `day` days after the epoch.
fn fact(number: u64, day: i64, model: &str, input: Option<u64>) -> Result<AttemptFact> {
    let finished = WallTime::from_micros(day * DAY + i64::try_from(number)?)?;
    Ok(AttemptFact {
        routing_context: Some(Default::default()),
        context: None,
        attempt_id: AttemptId::from_bytes(u128::from(number).to_be_bytes()),
        key: WorkKey::new(
            ProjectId::from_bytes([2; 16]),
            "g",
            "n",
            u32::try_from(number)?,
        )?,
        attempt_number: number,
        project_id: ProjectId::from_bytes([2; 16]),
        terminal_state: Outcome::Succeeded,
        cause_source: provenant_records::run::CauseSource::Unavailable,
        settlement_class: None,
        account_identity: provenant_records::AccountIdentity::unknown(),
        exit_code: Some(0),
        queued_at: finished,
        started_at: Some(finished),
        provider_ms: None,
        finished_at: finished,
        resolved_route: Some(RouteFact {
            provider: Some("p".into()),
            model: Some(model.into()),
            effort: Some("high".into()),
            account_label: Some("account".into()),
            account_key: None,
        }),
        usage: Usage {
            uncached_input: input,
            cache_read: Some(7_777),
            cache_write: Some(333),
            cache_write_1h: None,
            output_excluding_reasoning: Some(1_001),
            reasoning: Some(9),
        },
        reviewer: None,
        delivery_id: None,
        subject: None,
        head: None,
        output_refs: vec![],
        requested_route: None,
        applied_route: None,
        observed_route: None,
        verified_owner: None,
        lineage: vec![],
        tier: None,
        template: None,
        parent_node: None,
        slot_wait_ms: None,
        reason: None,
        trace: Default::default(),
        transcript: None,
    })
}

fn key(number: u64) -> Result<WorkKey> {
    Ok(WorkKey::new(
        ProjectId::from_bytes([2; 16]),
        "ledger-graph",
        format!("node-{number}"),
        1,
    )?)
}

fn settle(state: &Path, row: &Row) -> Result<Appended> {
    Ok(append(
        state,
        std::slice::from_ref(row),
        &SystemClock::new(),
        &CancelToken::new(),
    )?)
}

#[test]
fn a_settled_attempt_appends_one_row_even_when_settlement_is_retried() -> Result {
    let (_temp, state) = state()?;
    let prices = prices()?;
    let mut fact = fact(1, 20_000, "m", Some(12_345))?;
    fact.settlement_class = Some(provenant_records::run::SettlementClass::HandoffMissing);
    let row = row(&fact, &key(1)?, Some(&prices))?;
    assert_eq!(settle(&state, &row)?.added, 1);
    // A retried settlement adds nothing.
    let retried = settle(&state, &row)?;
    assert_eq!((retried.added, retried.present), (0, 1));
    let ledger = read(&state)?;
    assert!(ledger.unrecognised.is_empty(), "{:?}", ledger.unrecognised);
    assert_eq!(ledger.rows, [row]);
    let stored = &ledger.rows[0];
    assert_eq!(stored.attempt, fact.attempt_id.to_string());
    assert_eq!(stored.graph.as_str(), "ledger-graph");
    assert_eq!(stored.node.as_str(), "node-1");
    assert_eq!(stored.outcome, "succeeded");
    assert_eq!(stored.settlement_class.as_deref(), Some("handoff_missing"));
    assert_eq!(stored.tokens.reasoning, Some(9));
    Ok(())
}

#[test]
fn settled_attempt_row_preserves_partial_provider_identity() -> Result {
    let fact = {
        let mut fact = fact(1, 20_000, "m", Some(1))?;
        fact.account_identity =
            provenant_records::AccountIdentity::provider_observation("claude", "verified-key");
        fact
    };
    let expected = fact.account_identity.clone();
    let row = row(&fact, &key(1)?, None)?;
    assert_eq!(row.identity, expected);
    Ok(())
}

#[test]
fn concurrent_retries_count_an_attempt_once() -> Result {
    let (_temp, state) = state()?;
    let prices = prices()?;
    let row = row(&fact(1, 20_000, "m", Some(1))?, &key(1)?, Some(&prices))?;
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for _ in 0..8 {
            threads.push(scope.spawn(|| settle(&state, &row).map_err(|error| error.to_string())));
        }
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
    });
    let ledger = read(&state)?;
    assert!(ledger.unrecognised.is_empty());
    assert_eq!(ledger.rows, std::slice::from_ref(&row));
    assert_eq!(spend(&ledger.rows, None, None, None)?.attempts, 1);
    let directory = Directory::open_anchor(&state.join(DIRECTORY))?;
    let mut conflicting = row.clone();
    conflicting.outcome = "different".into();
    let segment = conflicting.segment();
    let mut line = serde_json::to_vec(&conflicting)?;
    line.push(b'\n');
    JsonLedger::new(&directory, OsStr::new(&segment)).append(&line)?;
    let ledger = read(&state)?;
    assert_eq!(ledger.rows, [row]);
    assert_eq!(ledger.unrecognised.len(), 1);
    assert!(ledger.unrecognised[0].line.is_some());
    Ok(())
}

#[test]
fn settled_cost_for_a_past_window_equals_the_telemetry_report() -> Result {
    let (_temp, state) = state()?;
    let prices = prices()?;
    let mut facts = Vec::new();
    for number in 1..=40 {
        let model = if number % 3 == 0 { "n" } else { "m" };
        // Odd token counts so per-attempt rounding would drift.
        facts.push(fact(
            number,
            20_000 + i64::try_from(number % 5)?,
            model,
            Some(number * 997),
        )?);
    }
    // An unpriced model and an unknown count: the totals become lower bounds.
    facts.push(fact(41, 20_002, "unpriced", Some(5))?);
    facts.push(fact(42, 20_003, "m", None)?);
    let rows = facts
        .iter()
        .enumerate()
        .map(|(index, fact)| -> Result<_> {
            Ok(row(fact, &key(index as u64 + 1)?, Some(&prices))?)
        })
        .collect::<Result<Vec<_>>>()?;
    let first = append(&state, &rows, &SystemClock::new(), &CancelToken::new())?;
    assert_eq!(first.added, 42);
    let second = append(&state, &rows, &SystemClock::new(), &CancelToken::new())?;
    assert_eq!((second.added, second.present), (0, 42));
    let ledger = read(&state)?;
    assert_eq!(ledger.rows.len(), 42);
    let windows = [
        (20_001, 20_003),
        (20_000, 20_005),
        (20_003, 20_004),
        (20_004, 20_005),
        (19_000, 19_001),
    ];
    for (since, until) in windows {
        let since = WallTime::from_micros(since * DAY)?;
        let until = WallTime::from_micros(until * DAY)?;
        let window = Window {
            since: Some(since),
            until: Some(until),
            ..Window::default()
        };
        let report = stats(facts.clone(), &prices, window)?.totals;
        let spend = spend(&ledger.rows, Some(since), Some(until), None)?;
        assert_eq!(spend.attempts, report.attempts);
        assert_eq!(
            serde_json::to_value(&spend.cost)?,
            serde_json::to_value(&report.cost)?
        );
    }
    Ok(())
}

#[test]
fn an_unrecognised_line_is_reported_by_segment_and_line() -> Result {
    let (_temp, state) = state()?;
    let prices = prices()?;
    let first = row(&fact(1, 20_000, "m", Some(1))?, &key(1)?, Some(&prices))?;
    settle(&state, &first)?;
    let segment = first.segment();
    let path = state.join(DIRECTORY).join(&segment);
    let mut text = std::fs::read_to_string(&path)?;
    text.push_str("not json\n");
    text.push_str("{\"format\":\"provenant.usage-ledger.v3\"}\n");
    text.push_str("{\"format\":\"provenant.usage-ledger.v3\",\"attempt\":\"x\"}\n");
    text.push_str("{\"torn");
    std::fs::write(&path, text)?;
    std::fs::write(state.join(DIRECTORY).join("notes.txt"), "stray")?;
    let ledger = read(&state)?;
    assert_eq!(ledger.rows.len(), 1);
    let found: Vec<_> = ledger
        .unrecognised
        .iter()
        .map(|item| (item.segment.as_str(), item.line))
        .collect();
    assert_eq!(
        found,
        [
            ("notes.txt", None),
            (segment.as_str(), Some(2)),
            (segment.as_str(), Some(3)),
            (segment.as_str(), Some(4)),
            (segment.as_str(), Some(5)),
        ]
    );
    // Appending reports them too, and a torn line does not swallow the new row.
    let second = row(&fact(2, 20_000, "m", Some(2))?, &key(2)?, Some(&prices))?;
    let appended = settle(&state, &second)?;
    assert_eq!(appended.added, 1);
    assert_eq!(appended.unrecognised.len(), 4);
    let ledger = read(&state)?;
    assert_eq!(ledger.rows, [first, second]);
    assert_eq!(ledger.unrecognised.len(), 5);
    Ok(())
}

#[test]
fn a_missing_ledger_reads_empty_and_an_empty_append_creates_nothing() -> Result {
    let (_temp, state) = state()?;
    assert_eq!(settle_all(&state, &[])?, Appended::default());
    assert!(!state.join(DIRECTORY).exists());
    let ledger = read(&state)?;
    assert!(ledger.rows.is_empty() && ledger.unrecognised.is_empty());
    Ok(())
}

fn settle_all(state: &Path, rows: &[Row]) -> Result<Appended> {
    Ok(append(
        state,
        rows,
        &SystemClock::new(),
        &CancelToken::new(),
    )?)
}

/// Spec: docs/specs/telemetry.md#usage-merges-by-declared-semantics
#[test]
fn usage_ledger_v4_round_trips_a_v3_fixture_and_is_idempotent() -> Result {
    let (_temp, state) = state()?;
    let directory = state.join(DIRECTORY);
    std::fs::create_dir_all(&directory)?;
    let segment = "2026-10-01.jsonl";
    let v3 = serde_json::json!({
        "format": V3_FORMAT,
        "source": "settlement",
        "project": "11111111111111111111111111111111",
        "graph": "g", "node": "n", "attempt": "a",
        "identity": serde_json::to_value(AccountIdentity::unknown())?,
        "outcome": "succeeded",
        "finished": "2026-10-01T00:00:00.000000Z",
        "tokens": {"uncached_input": 12, "cache_read": 3, "extra": {}},
    });
    let unmappable = {
        let mut value = v3.clone();
        value["source"] = serde_json::json!("future-source");
        value
    };
    let v4 = {
        let mut value = v3.clone();
        value["format"] = serde_json::json!(FORMAT);
        value["source"] = serde_json::json!("session_store");
        value
    };
    let lines = [
        serde_json::to_vec(&v3)?,
        serde_json::to_vec(&unmappable)?,
        serde_json::to_vec(&v4)?,
    ];
    let mut bytes = Vec::new();
    for line in &lines {
        bytes.extend_from_slice(line);
        bytes.push(b'\n');
    }
    std::fs::write(directory.join(segment), &bytes)?;

    let migrated = migrate_to_v4(&state)?;
    assert_eq!(migrated.unmapped.len(), 1);
    assert_eq!(migrated.unmapped[0].line, Some(2));
    let rewritten = std::fs::read(directory.join(segment))?;
    let values: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&rewritten)
        .into_iter::<serde_json::Value>()
        .map(|value| value.map_err(Into::into))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(values.len(), 3);
    assert_eq!(values[0]["format"], serde_json::json!(FORMAT));
    assert_eq!(values[0]["source"], serde_json::json!("session_store"));
    assert_eq!(values[0]["tokens"]["uncached_input"], serde_json::json!(12));
    assert_eq!(values[1], unmappable, "an unmappable line is not guessed");
    assert_eq!(values[2], v4, "a v4 line carries over unchanged");
    let sidecar = std::fs::read(directory.join(format!("{segment}.v3-unmapped")))?;
    assert_eq!(
        sidecar,
        lines[1].iter().copied().chain(*b"\n").collect::<Vec<u8>>()
    );

    let again = migrate_to_v4(&state)?;
    assert!(again.changed.is_empty(), "a second run changes nothing");
    Ok(())
}

/// Settlement reads a store after the attempt; it is not a cross-host ingest.
/// Spec: docs/specs/telemetry.md#attribution-is-detected-never-guessed
#[test]
fn a_settlement_row_is_a_session_store_observation() -> Result {
    let prices = prices()?;
    let row = row(&fact(1, 20_000, "m", Some(1))?, &key(1)?, Some(&prices))?;
    assert_eq!(row.source, UsageSource::SessionStore);
    assert_eq!(
        serde_json::to_value(row.source)?,
        serde_json::json!("session_store")
    );
    Ok(())
}

/// A v3 line written after install by an older process must not stay rejected
/// by the strict reader: the next write migrates it under the append lock.
/// Spec: docs/specs/state.md#format-changes-migrate-once-at-install
#[test]
fn a_stray_v3_row_is_migrated_when_the_ledger_is_opened_for_writing() -> Result {
    let (_temp, state) = state()?;
    let prices = prices()?;
    let first = row(&fact(1, 20_000, "m", Some(1))?, &key(1)?, Some(&prices))?;
    settle(&state, &first)?;
    let segment = first.segment();
    let v3 = serde_json::json!({
        "format": V3_FORMAT,
        "source": "settlement",
        "project": "11111111111111111111111111111111",
        "graph": "v3-graph", "node": "v3-node", "attempt": "stray",
        "identity": serde_json::to_value(AccountIdentity::unknown())?,
        "outcome": "succeeded",
        "finished": "2026-10-01T00:00:00.000000Z",
        "tokens": {"uncached_input": 12, "extra": {}},
    });
    let path = state.join(DIRECTORY).join(&segment);
    let mut bytes = std::fs::read(&path)?;
    bytes.extend_from_slice(&serde_json::to_vec(&v3)?);
    bytes.push(b'\n');
    std::fs::write(&path, &bytes)?;

    // Before a write, the strict reader reports the stray line.
    assert_eq!(read(&state)?.unrecognised.len(), 1);

    let second = row(&fact(2, 20_000, "m", Some(2))?, &key(2)?, Some(&prices))?;
    let appended = settle(&state, &second)?;
    assert_eq!(appended.added, 1);
    let ledger = read(&state)?;
    assert!(
        ledger.unrecognised.is_empty(),
        "the stray v3 row was migrated, not rejected forever: {:?}",
        ledger.unrecognised
    );
    assert_eq!(ledger.rows.len(), 3, "{:?}", ledger.rows);
    assert_eq!(
        ledger.rows[1].source,
        UsageSource::SessionStore,
        "settlement rows keep the store source"
    );
    Ok(())
}

/// The one-shot rewrite must take the same lock appends take, or a row added
/// between read and replace is lost.
/// Spec: docs/specs/state.md#format-changes-migrate-once-at-install
#[test]
fn the_v4_rewrite_refuses_to_run_while_a_writer_holds_the_lock() -> Result {
    let (_temp, state) = state()?;
    std::fs::create_dir_all(state.join(DIRECTORY))?;
    let root = Directory::open_anchor(&state)?;
    let _held = root.try_lock(OsStr::new(LOCK), LockMode::Exclusive)?;
    let result = migrate_to_v4(&state);
    assert!(result.is_err(), "a rewrite must not clobber a live writer");
    Ok(())
}
