//! The durable record of what collection passes removed. A pass reports to
//! whoever ran it, and nobody reads a scheduled pass, so each removal also
//! leaves a line here.
//! Spec: docs/specs/disk.md#removal-record
use super::{Error, GcData, worktrees};
use provenant_core::{Clock, WallTime};
use provenant_os::{
    clock::SystemClock,
    fs::{Directory, ledger::Ledger},
};
use provenant_records::custody::{RemovalEvidence, RemovalOutcome};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    path::{Path, PathBuf},
};

const SCHEMA: &str = "provenant.gc-removed.v1";
const FILE: &str = "removed.jsonl";

pub(super) fn path(state: &Path) -> PathBuf {
    state.join("gc").join(FILE)
}

#[derive(Serialize)]
struct Line<'a> {
    schema: &'static str,
    at: WallTime,
    /// What ran the pass: `schedule`, `pressure` or `command`.
    trigger: &'static str,
    #[serde(flatten)]
    removal: &'a Removal,
}

#[derive(Debug, Serialize)]
struct Removal {
    class: &'static str,
    /// A path, a ref, or a count for rows that have no name of their own.
    item: String,
    /// None when the class does not measure what it removes.
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tip: Option<String>,
    reason: String,
}

/// Removals this pass has already written down.
#[derive(Default)]
pub(super) struct Journal(BTreeSet<(&'static str, String)>);

impl Journal {
    /// Append every removal in `data` that an earlier call did not.
    pub(super) fn append(
        &mut self,
        state: &Path,
        trigger: &'static str,
        data: &GcData,
    ) -> Result<(), Error> {
        // The first row for an item wins: later ones repeat it in less detail.
        let mut written = self.0.clone();
        let mut fresh = removals(data);
        fresh.retain(|removal| written.insert((removal.class, removal.item.clone())));
        if fresh.is_empty() {
            return Ok(());
        }
        let root = Directory::open_anchor(state)?;
        match root.mkdir(OsStr::new("gc"), 0o700) {
            Err(error) if !error.is_exists() => return Err(error.into()),
            _ => {}
        }
        let directory = root.open_verified_directory(OsStr::new("gc"))?;
        let ledger = Ledger::new(&directory, OsStr::new(FILE));
        let at = SystemClock
            .wall_now()
            .map_err(|_| Error::GcObservation("the clock could not be read"))?;
        let last = fresh.len() - 1;
        for (index, removal) in fresh.iter().enumerate() {
            let line = Line {
                schema: SCHEMA,
                at,
                trigger,
                removal,
            };
            let mut line = serde_json::to_vec(&line).map_err(|_| Error::InvalidScope)?;
            line.push(b'\n');
            // Syncing the last line makes the ones before it durable too.
            if index == last {
                ledger.append(&line)?;
            } else {
                ledger.append_lossy(&line)?;
            }
        }
        self.0 = written;
        Ok(())
    }
}

fn removals(data: &GcData) -> Vec<Removal> {
    let mut rows = Rows::default();
    for entry in &data.report.removed {
        rows.path(
            "cargo_cache",
            &entry.path,
            entry.bytes,
            entry.reason.as_str(),
        );
    }
    for target in &data.build_dirs.removed {
        let reason = format!("{:?}", target.reason);
        rows.path("cargo_target", &target.path, target.bytes, &reason);
    }
    let state = &data.provider_state;
    for entry in &state.attempt_tmp {
        let reason = "settled attempt past its scratch limits";
        rows.path("attempt_scratch", &entry.path, entry.bytes, reason);
    }
    for entry in &state.partial_tmp {
        let reason = "part of a settled attempt's scratch; the rest waits for a later pass";
        rows.path("attempt_scratch", &entry.path, entry.bytes, reason);
    }
    for entry in &state.attempt_logs {
        let reason = "settled attempt past retention.logs_days";
        rows.path("attempt_log", &entry.path, entry.bytes, reason);
    }
    for path in &state.removed {
        let reason = "past retention.provider_state_days, or a reservation with no attempt";
        rows.path("provider_state", path, None, reason);
    }
    for entry in &state.payload.evicted {
        let reason = "payload store over retention.payload_cap";
        rows.path("payload", &entry.path, entry.bytes, reason);
    }
    for path in &data.discard_archives.removed {
        let reason = "past gc.discard_archive_retention";
        rows.path("discard_archive", path, None, reason);
    }
    for project in &data.retired_projects {
        let reason = "the repository has been gone past the idle lifetime";
        rows.path("project_binding", &project.common_dir, None, reason);
    }
    for project in &data.worktree_cleanup {
        worktree_rows(project, &mut rows);
    }
    let receipts = &data.port_receipts;
    for (class, count, bytes, reason) in [
        (
            "attempt_event",
            state.expired_events,
            None,
            "settled attempt past retention.provider_state_days",
        ),
        (
            "port_receipt",
            receipts.removed_receipts as u64,
            Some(receipts.bytes_freed),
            "expired receipt",
        ),
        ("chair_log", data.chair_logs.expired, None, "expired log"),
        (
            "graph_checkpoint",
            data.graph_checkpoints_removed as u64,
            None,
            "expired checkpoint",
        ),
        (
            "import_pin",
            data.import_pins as u64,
            None,
            "its attempt is settled",
        ),
    ] {
        if count > 0 {
            rows.push(class, format!("{count} row(s)"), bytes, None, reason);
        }
    }
    rows.0
}

fn worktree_rows(project: &worktrees::WorktreeGcReport, rows: &mut Rows) {
    if project.dry_run {
        return;
    }
    for lane in &project.worktrees.removed {
        let row = project.candidates.iter().find(|row| row.path == lane.path);
        let evidence = project.removals.iter().find_map(|record| {
            let RemovalOutcome::Removed { evidence, .. } = &record.outcome else {
                return None;
            };
            (record.subject.worktree_path().as_deref() == Some(lane.path.as_path()))
                .then(|| allowed_by(evidence))
        });
        rows.push(
            "git_worktree",
            lane.path.display().to_string(),
            row.and_then(|row| row.bytes),
            Some(lane.head.to_string()),
            evidence
                .as_deref()
                .or(row.and_then(|row| row.detail.as_deref()))
                .unwrap_or("clean, and another ref holds its commit"),
        );
    }
    for artefact in &project.refs {
        if artefact.outcome != worktrees::ArtefactState::Removed {
            continue;
        }
        let evidence = artefact.removal.as_ref().and_then(|record| {
            let RemovalOutcome::Removed { evidence, .. } = &record.outcome else {
                return None;
            };
            Some(allowed_by(evidence))
        });
        rows.push(
            "git_ref",
            artefact.name.clone(),
            None,
            artefact.head.map(|tip| tip.to_string()),
            evidence
                .as_deref()
                .or(artefact.reason.as_deref())
                .unwrap_or("landed"),
        );
    }
    // A retirement finished for an earlier pass has a record but no row above.
    // A ref's record carries only its digest, so the tip is what recovers it.
    for record in &project.removals {
        let RemovalOutcome::Removed { evidence, .. } = &record.outcome else {
            continue;
        };
        let (class, item) = match record.subject.worktree_path() {
            Some(path) => ("git_worktree", path.display().to_string()),
            None if project
                .refs
                .iter()
                .any(|row| row.removal.as_ref() == Some(record)) =>
            {
                continue;
            }
            None => ("git_ref", record.subject.id.clone()),
        };
        rows.push(
            class,
            item,
            None,
            Some(record.tip.to_string()),
            &allowed_by(evidence),
        );
    }
    for entry in project.output.iter().chain(&project.idle_output) {
        if entry.removed {
            rows.path("worktree_output", &entry.path, entry.bytes, &entry.reason);
        }
    }
    for entry in &project.caches {
        rows.path(
            "cargo_cache",
            &entry.path,
            entry.bytes,
            entry.reason.as_str(),
        );
    }
}

fn allowed_by(evidence: &RemovalEvidence) -> String {
    match evidence {
        RemovalEvidence::Landing { evidence } => format!("{:?}", evidence.predicate),
        RemovalEvidence::ExplicitDiscard { .. } => "discarded on request".into(),
        RemovalEvidence::IdleRetirement { .. } => "idle and clean; its branch stays".into(),
    }
}

#[derive(Default)]
struct Rows(Vec<Removal>);

impl Rows {
    fn path(
        &mut self,
        class: &'static str,
        path: &Path,
        bytes: impl Into<Option<u64>>,
        reason: &str,
    ) {
        self.push(
            class,
            path.display().to_string(),
            bytes.into(),
            None,
            reason,
        );
    }

    fn push(
        &mut self,
        class: &'static str,
        item: String,
        bytes: Option<u64>,
        tip: Option<String>,
        reason: &str,
    ) {
        self.0.push(Removal {
            class,
            item,
            bytes,
            tip,
            reason: reason.to_owned(),
        });
    }
}
