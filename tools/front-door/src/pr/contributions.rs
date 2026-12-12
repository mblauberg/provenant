//! Host-only capture and retained contribution reader. Never consult peer stores.
use super::{Result, successful};
use crate::{emit, fail, roots};
use provenant_cli::Globals;
use provenant_core::{CancelToken, GitOid, ProjectId, WallTime};
use provenant_os::clock::SystemClock;
use provenant_records::{CommandResult, Outcome};
use provenant_run::{Contributions, PullRequest, Request};
use serde_json::json;
use std::{path::Path, time::Duration};

fn repository(state: &Path, project: &Path) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Repository {
        #[serde(rename = "nameWithOwner")]
        name: String,
    }
    let bytes = successful(super::forge_execute(
        state,
        project,
        &["gh", "repo", "view", "--json", "nameWithOwner"],
        &provenant_config::ports::Request::within(Duration::from_secs(60)),
        false,
        None,
    )?)?;
    Ok(serde_json::from_slice::<Repository>(&bytes)?
        .name
        .to_ascii_lowercase())
}

fn project_id(resolved: &roots::Resolved) -> Result<Option<ProjectId>> {
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let runtime =
        provenant_confinement::UtilityRuntime::read_only(git, resolved.roots.state.as_path())?;
    let location = runtime
        .project_location(
            &provenant_os::exec::SystemExecutor::new(1)?,
            &resolved.project,
            provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
            &CancelToken::new(),
        )?
        .location;
    Ok(
        provenant_config::lookup_project(&resolved.roots, &location)?
            .map(|binding| binding.project_id()),
    )
}

/// One command owns one repository lookup, including bind and close retries.
pub(super) struct Tracker {
    resolved: roots::Resolved,
    project: Option<ProjectId>,
    repository: String,
}

impl Tracker {
    pub(super) fn resolve(globals: &Globals) -> Result<Self> {
        Self::new(roots::resolve(
            globals,
            roots::Workspace::Checkout,
            roots::Product::Optional,
        )?)
    }

    pub(super) fn new(resolved: roots::Resolved) -> Result<Self> {
        Ok(Self {
            project: project_id(&resolved)?,
            repository: repository(resolved.roots.state.as_path(), &resolved.project)?,
            resolved,
        })
    }

    fn pr(&self, number: u64) -> PullRequest {
        PullRequest {
            repository: self.repository.clone(),
            number,
        }
    }

    pub(super) fn bind(&self, branch: &str, number: u64, head: GitOid) -> Result<()> {
        let project = self.project.ok_or_else(unbound)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let call = Request {
            clock: &clock,
            cancel: &cancel,
        };
        let db = Contributions::open(self.resolved.roots.state.as_path(), &call)?;
        let pr = self.pr(number);
        for candidate in db.open_bindings(project, branch, &call)? {
            if candidate == pr {
                continue;
            }
            let swept = (|| -> Result<()> {
                let (state, ended_at) = self.observed_end(&candidate)?;
                if matches!(state.as_str(), "CLOSED" | "MERGED") {
                    db.close_at(project, &candidate, ended_at, &call)?;
                }
                Ok(())
            })();
            if let Err(error) = swept {
                warn(
                    Some(candidate.number),
                    &format!("stale binding sweep failed: {error}"),
                );
            }
        }
        db.bind(project, branch, &pr, head, &call)?;
        use provenant_records::custody::{Subject, SubjectKind};
        if let Err(error) = crate::custody::acquire(
            &self.resolved,
            &[
                Subject::new(SubjectKind::Pr, number.to_string()),
                Subject::new(SubjectKind::Branch, branch),
            ],
        ) {
            warn(Some(number), &format!("custody pending: {error}"));
        }
        Ok(())
    }

    /// GitHub state and end time of a PR from one gh call.
    fn observed_end(&self, pr: &PullRequest) -> Result<(String, Option<WallTime>)> {
        let bytes = successful(super::forge_execute(
            self.resolved.roots.state.as_path(),
            &self.resolved.project,
            &[
                "gh",
                "pr",
                "view",
                &pr.number.to_string(),
                "--repo",
                &pr.repository,
                "--json",
                "state,mergedAt,closedAt",
            ],
            &provenant_config::ports::Request::within(Duration::from_secs(60)),
            false,
            None,
        )?)?;
        parse_end(&bytes)
    }

    pub(super) fn close(&self, number: u64) -> Result<()> {
        let project = self.project.ok_or_else(unbound)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let call = Request {
            clock: &clock,
            cancel: &cancel,
        };
        // A status observation must never create a store.
        let closed = if Contributions::open_read_only(self.resolved.roots.state.as_path(), &call)?
            .is_some()
        {
            // An unreadable end time still closes the binding, without reassignment.
            let ended_at = self
                .observed_end(&self.pr(number))
                .map(|(_, ended_at)| ended_at)
                .unwrap_or_else(|error| {
                    warn(Some(number), &format!("PR end time unavailable: {error}"));
                    None
                });
            Contributions::open(self.resolved.roots.state.as_path(), &call)?.close_at(
                project,
                &self.pr(number),
                ended_at,
                &call,
            )?
        } else {
            false
        };
        if !closed {
            warn(
                Some(number),
                &"no open contribution binding to close; the binding is missing or was already closed",
            );
        }
        Ok(())
    }
}

/// GitHub reports whole seconds, and the instant is compared with the local
/// clock that stamped `queued_at`, so skew can misplace attempts near the boundary.
fn parse_end(bytes: &[u8]) -> Result<(String, Option<WallTime>)> {
    #[derive(serde::Deserialize)]
    struct State {
        state: String,
        #[serde(rename = "mergedAt")]
        merged_at: Option<String>,
        #[serde(rename = "closedAt")]
        closed_at: Option<String>,
    }
    let view = serde_json::from_slice::<State>(bytes)?;
    let ended_at = match view.merged_at.or(view.closed_at) {
        Some(text) => {
            let stamp: jiff::Timestamp = text.parse()?;
            Some(WallTime::from_micros(stamp.as_microsecond())?)
        }
        None => None,
    };
    Ok((view.state, ended_at))
}

/// Workflow success must not depend on optional attribution storage.
pub(super) fn warn(number: Option<u64>, error: &dyn std::fmt::Display) {
    let label = number.map_or_else(|| "N".into(), |number| number.to_string());
    provenant_records::warning::warn(
        provenant_records::warning::Warning::new(
            provenant_records::warning::PR_CONTRIBUTION_BINDING_FAILED,
            format!("PR contribution capture failed: {error}"),
            provenant_records::warning::detected_source(
                provenant_records::warning::PR_CONTRIBUTION_BINDING_FAILED,
            ),
        )
        .subject(label.clone())
        .next_step(provenant_records::command_result::NextStep::condition(
            format!("retry `provenant pr contributions {label} --bind`"),
        )),
    );
}

/// Project retained local contributors; unavailable evidence stays null.
pub(super) fn projected_lanes(
    globals: &Globals,
    numbers: &[u64],
    repository: &str,
) -> Option<Vec<provenant_records::wire::LaneRow>> {
    let resolved = roots::resolve(
        globals,
        roots::Workspace::Checkout,
        roots::Product::Optional,
    )
    .ok()?;
    let project = project_id(&resolved).ok()?;
    let tracker = Tracker {
        resolved,
        project,
        repository: repository.to_ascii_lowercase(),
    };
    let resolved = &tracker.resolved;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let db = Contributions::open_read_only(resolved.roots.state.as_path(), &call).ok()??;
    let edge = provenant_cli::run::Edge {
        roots: &resolved.roots,
        home: &resolved.home,
        assets: &resolved.assets,
        cwd: &resolved.project,
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut attempts = Vec::new();
    for number in numbers {
        for contribution in db.for_pr(&tracker.pr(*number), &call).ok()? {
            if !seen.insert(contribution.attempt) {
                continue;
            }
            attempts.push(contribution.attempt);
        }
    }
    let census = (!attempts.is_empty())
        .then(|| {
            provenant_supervisor::census::ProcessObserver::census(
                &provenant_supervisor::census::SystemProcessObserver,
                provenant_supervisor::census::MAX_CENSUS_ENTRIES,
            )
            .ok()
        })
        .flatten();
    let mut lanes = Vec::new();
    for attempt in attempts {
        lanes.push(
            provenant_cli::run::project_retained_attempt_with_census(
                attempt,
                &edge,
                census.as_ref().ok_or(()),
            )
            .ok()?,
        );
    }
    Some(lanes)
}

pub(super) fn run(number: u64, bind_requested: bool, globals: &Globals) -> u8 {
    const LEAF: &str = "pr contributions";
    let result = (|| -> Result<_> {
        let resolved = roots::resolve(
            globals,
            roots::Workspace::Checkout,
            roots::Product::Optional,
        )?;
        let tracker = Tracker::new(resolved)?;
        let resolved = &tracker.resolved;
        let pr = tracker.pr(number);
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let call = Request {
            clock: &clock,
            cancel: &cancel,
        };
        let project_bound = tracker.project.is_some();
        if bind_requested {
            if !project_bound {
                return Err(unbound().into());
            }
            let view = super::land::pull(
                resolved.roots.state.as_path(),
                &resolved.project,
                &number.to_string(),
            )?;
            if view.cross_repository {
                return Err("cannot bind a fork PR to a local namesake branch".into());
            }
            let bound = tracker.bind(
                &view.branch,
                number,
                super::head(
                    resolved.roots.state.as_path(),
                    &resolved.project,
                    &number.to_string(),
                )?,
            );
            let closed = if matches!(view.state.as_str(), "CLOSED" | "MERGED") {
                tracker.close(number)
            } else {
                Ok(())
            };
            bound.and(closed)?;
        }
        let db = Contributions::open_read_only(resolved.roots.state.as_path(), &call)?;
        let attempts = db
            .as_ref()
            .map(|db| db.for_pr(&pr, &call))
            .transpose()?
            .unwrap_or_default();
        let truncated = db
            .as_ref()
            .map(|db| db.truncated_for_pr(&pr, &call))
            .transpose()?
            .unwrap_or(false);
        let skipped_sealed = db
            .as_ref()
            .map(|db| db.skipped_sealed_for_pr(&pr, &call))
            .transpose()?
            .unwrap_or(0);
        let reassigned = db
            .as_ref()
            .map(|db| db.reassigned_from_pr(&pr, &call))
            .transpose()?
            .unwrap_or(0);
        let unplaced = db
            .as_ref()
            .map(|db| db.unplaced_for_pr(&pr, &call))
            .transpose()?
            .unwrap_or(0);
        let ambiguous = attempts.iter().any(|row| row.ambiguous);
        let bound = project_bound
            && db
                .as_ref()
                .map(|db| db.is_bound(&pr, &call))
                .transpose()?
                .unwrap_or(false);
        let coverage = if !bound {
            "unbound"
        } else if truncated {
            "truncated"
        } else if skipped_sealed > 0 {
            "skipped"
        } else if ambiguous {
            "ambiguous"
        } else {
            "captured"
        };
        let config = provenant_cli::config_reads::read_for(&resolved.roots, "pr contributions")?;
        let local = provenant_config::lookup_host(&resolved.roots)?;
        let peers: Vec<_> = config
            .domains
            .fabric
            .peers
            .keys()
            .cloned()
            .chain(
                config
                    .domains
                    .fabric
                    .home_hosts
                    .iter()
                    .filter(|(_, host)| Some(**host) != local)
                    .map(|(name, _)| name.clone()),
            )
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut text = format!(
            "{} #{}: {} local attempts\n",
            pr.repository,
            number,
            attempts.len()
        );
        for attempt in &attempts {
            let weight = attempt
                .weight_millionths
                .map_or_else(|| "unknown".into(), |value| format!("{value}/1000000"));
            text.push_str(&format!(
                "{} role={} model={} account={} weight={} outcome={} queued_at={} finished_at={} pr_count={} ambiguous={} truncated={}\n",
                attempt.attempt,
                attempt.role.as_deref().unwrap_or("unknown"),
                attempt.model.as_deref().unwrap_or("unknown"),
                attempt.account.as_deref().unwrap_or("unknown"),
                weight,
                attempt.outcome.map_or_else(|| "unknown".into(), |outcome| serde_json::to_value(outcome).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_else(|| "unknown".into())),
                attempt.queued_at.map_or_else(|| "unknown".into(), |time| time.to_string()),
                attempt.finished_at.map_or_else(|| "unknown".into(), |time| time.to_string()),
                attempt.pr_count, attempt.ambiguous, attempt.truncated
            ));
        }
        text.push_str(&format!(
            "local_attempts: {coverage}\nskipped_sealed: {skipped_sealed}\nreassigned: {reassigned}\nunplaced: {unplaced}\n"
        ));
        text.push_str(&format!(
            "peer_attempts: unknown (known hosts: {})\n",
            if peers.is_empty() {
                "unknown".into()
            } else {
                peers.join(", ")
            }
        ));
        Ok((
            json!({"pull_request":pr,"attempts":attempts,
            "coverage":{"local_attempts":coverage, "ambiguous":ambiguous,"truncated":truncated,"skipped_sealed":skipped_sealed,"reassigned":reassigned,"unplaced":unplaced, "peer_attempts":"unknown","known_peer_hosts":peers}}),
            text,
        ))
    })();
    match result {
        Ok((data, text)) => emit(
            &CommandResult::new(LEAF, Outcome::Ok, data),
            globals,
            &text,
            true,
        ),
        Err(error) => fail(
            LEAF,
            Outcome::Error,
            super::code_of(error.as_ref(), "PR_CONTRIBUTIONS"),
            &error.to_string(),
            provenant_records::command_result::NextStep::condition(
                "check the reported forge read error and credentials, then rerun `provenant pr contributions`",
            ),
            globals,
        ),
    }
}

fn unbound() -> super::Refused {
    super::Refused::new(
        "PR_PROJECT_UNBOUND",
        "project is unbound; register the project before binding contributions",
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn end_time_prefers_merge_and_tolerates_nulls() {
        let (state, at) = super::parse_end(br#"{"state":"MERGED","mergedAt":"2026-01-02T03:04:05Z","closedAt":"2026-01-02T03:04:06Z"}"#).unwrap();
        assert_eq!(state, "MERGED");
        assert_eq!(at.unwrap().as_micros(), 1_767_323_045_000_000);
        let (_, at) = super::parse_end(
            br#"{"state":"CLOSED","mergedAt":null,"closedAt":"2026-01-02T03:04:06Z"}"#,
        )
        .unwrap();
        assert_eq!(at.unwrap().as_micros(), 1_767_323_046_000_000);
        let (_, at) =
            super::parse_end(br#"{"state":"CLOSED","mergedAt":null,"closedAt":null}"#).unwrap();
        assert!(at.is_none());
    }
}
