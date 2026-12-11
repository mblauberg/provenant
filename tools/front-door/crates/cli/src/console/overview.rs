//! Compact local menu read, composed from bounded owner batches.
use super::{Error, Project};
use provenant_core::{ActorId, CancelToken, Clock, ProjectId, Roots};
use provenant_os::clock::SystemClock;
use provenant_run::{ExecutionContext, RunStore};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn read(roots: &Roots, projects: &[Project]) -> Result<Value, Error> {
    const BYTE_BUDGET: usize = 1_048_576;
    let labels: BTreeMap<_, _> = projects
        .iter()
        .map(|p| (p.project_id.to_string(), p.label.clone()))
        .collect();
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let remaining_bytes = BYTE_BUDGET;
    let run_call = provenant_run::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let context = ExecutionContext {
        state_root: roots.state.clone(),
        project_id: projects
            .first()
            .map_or(ProjectId::from_bytes([0; 16]), |p| p.project_id),
        actor_id: ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let mut lanes = Vec::new();
    let (mut running, mut attention_count) = (0usize, 0usize);
    let census = provenant_supervisor::census::ProcessObserver::census(
        &provenant_supervisor::census::SystemProcessObserver,
        provenant_supervisor::census::MAX_CENSUS_ENTRIES,
    )
    .ok();
    let run = match RunStore::open_read_only(&context, &run_call) {
        Ok(Some(store)) => match store.overview_attempts(128, remaining_bytes, &run_call) {
            Ok(batch) => {
                for item in batch.attempts {
                    let Some(label) = labels.get(&item.project_id.to_string()) else {
                        continue;
                    };
                    let row = crate::run::project_lane_with_census(
                        &item.record,
                        &[],
                        roots.state.as_path(),
                        clock.wall_now().ok(),
                        true,
                        census.as_ref().ok_or(()),
                    );
                    let (active, attention) =
                        super::projection::overview_activity(row.presence, &item.record.state);
                    running += usize::from(active);
                    attention_count += usize::from(attention);
                    if active || attention {
                        let key = &item.record.key;
                        let attempt = serde_json::to_value(row).map_err(|_| Error::Encode)?;
                        lanes.push(super::projection::overview_lane(
                            &json!(item.project_id),
                            label,
                            &serde_json::to_value(key).map_err(|_| Error::Encode)?,
                            &item.title,
                            &attempt,
                            &serde_json::to_value(item.record.queued_at)
                                .map_err(|_| Error::Encode)?,
                            attention,
                        ));
                    }
                }
                if batch.truncated {
                    "partial"
                } else {
                    "complete"
                }
            }
            Err(_) => "unavailable",
        },
        Err(provenant_run::RunError::Version(_)) => "incompatible",
        // A healthy host with no run store has no lanes, not unreadable state.
        // Board and tree already report this as `empty`; overview must agree.
        Ok(None) => "empty",
        Err(_) => "unavailable",
    };
    // Overview reads only this host's stores; it never traverses nested runs,
    // so their coverage is declared unavailable, not measured.
    Ok(super::projection::overview(
        &lanes,
        running,
        attention_count,
        run,
    ))
}
