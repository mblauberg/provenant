use super::*;

/// The worktree facts attached to a `status --json` lane row. The path stays
/// inside the structured path envelope; the base is the owner's pinned commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LaneWorktree {
    pub path: provenant_records::StructuredPathWire,
    pub base: String,
}

/// The Git common directory for a primary checkout or a linked worktree.
fn worktree_common(project: &Path) -> Option<PathBuf> {
    let dotgit = project.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let text = std::fs::read_to_string(&dotgit).ok()?;
    let relative = text.lines().next()?.strip_prefix("gitdir: ")?.trim();
    let gitdir = if Path::new(relative).is_absolute() {
        PathBuf::from(relative)
    } else {
        project.join(relative)
    };
    gitdir.parent()?.parent().map(Path::to_path_buf)
}

/// Join each attempt to the checkout recorded in `provenant-owner.json`. A
/// missing or unreadable index yields no facts; status never guesses a path.
pub fn worktree_index(
    project: &Path,
) -> std::collections::BTreeMap<provenant_core::AttemptId, LaneWorktree> {
    let Some(common) = worktree_common(project) else {
        return std::collections::BTreeMap::new();
    };
    let Ok(owners) = provenant_confinement::worktrees::worktree_owner_index(&common) else {
        return std::collections::BTreeMap::new();
    };
    owners
        .into_iter()
        .filter_map(|(path, owner)| {
            let attempt = owner.attempt_id?;
            let path = provenant_records::StructuredPathWire::from_path(&path).ok()?;
            Some((
                attempt,
                LaneWorktree {
                    path,
                    base: owner.base,
                },
            ))
        })
        .collect()
}

fn full_wait_reason(reason: &str) -> String {
    reason.to_owned()
}

pub(super) fn lane_reason(lane: &run::AttemptRecord, waits: &[run::LaneWait]) -> Option<String> {
    state_and_reason(&lane.state).1.or_else(|| {
        waits
            .iter()
            .find(|wait| wait.attempt_id == lane.attempt_id)
            .map(|wait| full_wait_reason(&wait.waiting_for.description()))
    })
}

pub(super) fn structured_path_text(value: &Value) -> Option<String> {
    let path: provenant_records::StructuredPathWire = serde_json::from_value(value.clone()).ok()?;
    Some(path.to_path_buf().ok()?.to_string_lossy().into_owned())
}

pub(super) fn lane_query(all: bool, limit: u64, after: u64) -> run::LaneQuery {
    run::LaneQuery {
        targets: Vec::new(),
        all,
        limit,
        after,
        newest_first: false,
        owner: None,
        unseen_after: None,
    }
}

/// Artifact paths live under the session's execution root, which a nested
/// lane keeps apart from the global configuration root.
pub(super) fn artifact(root: &Path, record: &run::AttemptRecord, name: &str) -> PathBuf {
    root.join(format!("attempts/{}/{name}", record.attempt_id))
}

/// The projected state and recorded terminal reason.
pub fn state_and_reason(state: &run::AttemptState) -> (String, Option<String>) {
    provenant_records::wire::LaneRow::state_and_reason(state)
}

/// Read one retained attempt, by the id a contribution recorded, without
/// reaping or changing its history.
pub fn project_retained_attempt(
    id: AttemptId,
    edge: &Edge<'_>,
) -> Result<provenant_records::wire::LaneRow, Fail> {
    let census = provenant_supervisor::census::ProcessObserver::census(
        &provenant_supervisor::census::SystemProcessObserver,
        provenant_supervisor::census::MAX_CENSUS_ENTRIES,
    )
    .ok();
    project_retained_attempt_with_census(id, edge, census.as_ref().ok_or(()))
}

/// Project one retained attempt while sharing a command's bounded host census
/// across a batch of contributions.
pub fn project_retained_attempt_with_census(
    id: AttemptId,
    edge: &Edge<'_>,
    census: std::result::Result<&provenant_supervisor::census::Census, ()>,
) -> Result<provenant_records::wire::LaneRow, Fail> {
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = request(&clock, &cancel)?;
    let session = read_session(edge, &call)?;
    let record = session.store.record_observed(id, &call)?;
    Ok(project_lane_with_census(
        &record,
        &[],
        session.context.state_root.as_path(),
        clock.wall_now().ok(),
        record.superseded_by.is_none(),
        census,
    ))
}

/// Bounded artifact evidence for the shared status/wait projection. Reads the
/// sealed handoff rather than reparsing a provider transcript.
pub fn status_evidence(
    store: &run::RunStore,
    context: &run::ExecutionContext,
    record: &run::AttemptRecord,
    call: &run::Request<'_>,
) -> Value {
    let provider_error = matches!(
        record.state,
        run::AttemptState::Terminal {
            outcome: run::Outcome::Failed,
            ..
        }
    )
    .then(|| {
        output::provider_error_with(|part, range| {
            store
                .read_output(record.attempt_id, part, range, context, call)
                .ok()
        })
    })
    .flatten();
    let handoff = store.handoff(record).unwrap_or_else(|_| {
        Err(provenant_records::handoff::HandoffError::new(
            "$",
            "handoff snapshot unreadable",
        ))
    });
    json!({"provider_error": provider_error, "handoff": handoff})
}

/// `status --full` renders the same one projection that `output` and `result`
/// use: host facts first, then the lane's handoff and verify labelled as
/// claims. An unobserved exit code stays unknown.
/// Spec: docs/specs/lane-contracts.md#result-projection
pub fn status_full_summary(row: &Value, attempt: AttemptId) -> String {
    crate::console::projection::output_result_projection(row, attempt).render()
}

pub fn project_lane(
    lane: &run::AttemptRecord,
    waits: &[run::LaneWait],
    root: &Path,
    now_wall: Option<WallTime>,
    observe_host: bool,
) -> provenant_records::wire::LaneRow {
    project_lane_inner(
        lane,
        waits,
        root,
        now_wall,
        (HostView::from_observation(observe_host), &[]),
        PresenceEvidence {
            census: None,
            unknown_when_unobserved: false,
            relayed: None,
        },
    )
}

/// Ids of every live (non-terminal) lane in the store, across all projects.
/// A read-only caller uses this before a release swap to name attempts that may
/// still settle under the new format. An install replaces the shared binary for
/// every project under the state root, not only the current checkout.
pub fn live_attempt_ids(
    store: &run::RunStore,
    call: &run::Request<'_>,
) -> run::Result<Vec<String>> {
    store.live_attempt_ids_all_projects(call)
}

/// Project a status row using one bounded process census shared by the caller.
/// `Err(())` records that census was unavailable, so each live attempt stays
/// explicitly unknown instead of triggering one fresh host scan per row,
/// while a sealed exit can still report settlement pending. A false
/// `observe_host` also stays unknown for running attempts because this host
/// cannot prove a remote writer dead or live.
pub fn project_lane_with_census(
    lane: &run::AttemptRecord,
    waits: &[run::LaneWait],
    root: &Path,
    now_wall: Option<WallTime>,
    observe_host: bool,
    census: std::result::Result<&provenant_supervisor::census::Census, ()>,
) -> provenant_records::wire::LaneRow {
    project_lane_inner(
        lane,
        waits,
        root,
        now_wall,
        (HostView::from_observation(observe_host), &[]),
        PresenceEvidence {
            census: Some(census),
            unknown_when_unobserved: true,
            relayed: None,
        },
    )
}

pub fn project_lane_with_admission(
    lane: &run::AttemptRecord,
    waits: &[run::LaneWait],
    root: &Path,
    now_wall: Option<WallTime>,
    observe_host: bool,
    census: std::result::Result<&provenant_supervisor::census::Census, ()>,
    holders: &[provenant_os::admission::HeldInfo],
) -> provenant_records::wire::LaneRow {
    project_lane_inner(
        lane,
        waits,
        root,
        now_wall,
        (HostView::from_observation(observe_host), holders),
        PresenceEvidence {
            census: Some(census),
            unknown_when_unobserved: true,
            relayed: None,
        },
    )
}

/// Project a row from a peer's own liveness observation instead of this host's
/// census. The caller relays the observation with the attempt record; old
/// output is never used here to infer that a writer is still alive.
pub fn project_lane_with_relayed_presence(
    lane: &run::AttemptRecord,
    waits: &[run::LaneWait],
    root: &Path,
    now_wall: Option<WallTime>,
    presence: provenant_records::wire::LanePresence,
) -> provenant_records::wire::LaneRow {
    project_lane_inner(
        lane,
        waits,
        root,
        now_wall,
        (HostView::Unobserved, &[]),
        PresenceEvidence {
            census: None,
            unknown_when_unobserved: true,
            relayed: Some(presence),
        },
    )
}

/// This host's census observation of one attempt, to relay with its status.
/// A reader on another host cannot run this census itself; it must see the
/// owner's result rather than guess from the age of relayed output events.
pub fn relayed_presence(
    root: &Path,
    lane: &run::AttemptRecord,
) -> Option<provenant_records::wire::LanePresence> {
    use provenant_records::wire::LanePresence;
    if !matches!(lane.state, run::AttemptState::Running { .. }) {
        return None;
    }
    let census = provenant_supervisor::census::ProcessObserver::census(
        &provenant_supervisor::census::SystemProcessObserver,
        provenant_supervisor::census::MAX_CENSUS_ENTRIES,
    )
    .ok();
    let observed = match census.as_ref() {
        Some(census) => run::attempt_presence_with_census(root, lane, census),
        None => run::attempt_presence_with_unavailable_census(root, lane),
    };
    observed.map(|presence| match presence {
        run::AttemptPresence::Live => LanePresence::Live,
        run::AttemptPresence::Unattended => LanePresence::Unattended,
        run::AttemptPresence::Unknown => LanePresence::Unknown,
        run::AttemptPresence::Settling => LanePresence::Settling,
    })
}

/// Project a row for a reader that may be on another host. Presence comes from
/// this host's sealed evidence without a census, so a finished attempt reads
/// as settling. The row includes artefact paths while retaining host file
/// observation boundaries.
pub fn project_lane_presence_only(
    lane: &run::AttemptRecord,
    root: &Path,
    now_wall: Option<WallTime>,
) -> provenant_records::wire::LaneRow {
    project_lane_inner(
        lane,
        &[],
        root,
        now_wall,
        (HostView::PresenceOnly, &[]),
        PresenceEvidence {
            census: Some(Err(())),
            unknown_when_unobserved: true,
            relayed: None,
        },
    )
}

/// What a lane projection may read from, and publish about, this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostView {
    /// Nothing: running attempts stay unknown and no host path is projected.
    Unobserved,
    /// Presence evidence without additional host file observation.
    PresenceOnly,
    /// Presence plus host-local artefact paths for a caller on this host.
    Local,
}

impl HostView {
    fn from_observation(observe_host: bool) -> Self {
        if observe_host {
            Self::Local
        } else {
            Self::Unobserved
        }
    }

    fn observes_presence(self) -> bool {
        !matches!(self, Self::Unobserved)
    }

    fn projects_host_artifacts(self) -> bool {
        matches!(self, Self::Local)
    }
}

pub fn admission_holder_description(h: &provenant_os::admission::HeldInfo) -> String {
    let base = format!(
        "slot {}: {}",
        h.slot,
        admission_actor_description(h.pid, h.attempt_id.as_deref(), h.lane.as_ref())
    );
    match &h.command {
        // The holder's masked argv names the command actually blocking the
        // slot, so a lock wait is distinguishable from a hung writer.
        Some(command) => format!("{base} running {command}"),
        None => base,
    }
}

pub fn admission_actor_description(
    pid: i64,
    attempt: Option<&str>,
    lane: Option<&provenant_os::admission::LaneIdentity>,
) -> String {
    match (lane, attempt) {
        (Some(lane), _) => format!(
            "project {} lane {} (pid {})",
            lane.project.display(),
            lane.name,
            pid
        ),
        (None, Some(attempt)) => format!("attempt {attempt} (pid {pid})"),
        (None, None) => format!("pid {pid}"),
    }
}

/// Stall age starts at the last output or provider start, and only a live
/// writer can be silent rather than lost.
fn stalled_projection(
    lane: &run::AttemptRecord,
    now: Option<WallTime>,
    source: provenant_records::wire::LastEventSource,
    presence: Option<provenant_records::wire::LanePresence>,
) -> Option<bool> {
    if source == provenant_records::wire::LastEventSource::Queued
        || presence != Some(provenant_records::wire::LanePresence::Live)
    {
        return None;
    }
    now.map(|now| run::stalled_at(lane, now, true))
}

/// The newest durable activity and the field that supplied its timestamp.
pub fn lane_last_event(
    lane: &run::AttemptRecord,
) -> (WallTime, provenant_records::wire::LastEventSource) {
    use provenant_records::wire::LastEventSource;
    lane.last_output_at
        .map(|at| (at, LastEventSource::Output))
        .or_else(|| lane.started_at.map(|at| (at, LastEventSource::Started)))
        .unwrap_or((lane.queued_at, LastEventSource::Queued))
}

/// Project a lane after the owner has loaded its bounded host observations.
/// This pure seam supplies the common fields derived from the retained record
/// and wait row, then assembles the typed wire projection used by console and
/// fixture generation. `facts` contains only already loaded observations.
pub fn project_lane_with_loaded_facts(
    lane: &run::AttemptRecord,
    wait: Option<&run::LaneWait>,
    root: &Path,
    now_wall: Option<WallTime>,
    path_visible: bool,
    host_artifacts: bool,
    mut facts: provenant_records::wire::LaneProjectionFacts,
) -> provenant_records::wire::LaneRow {
    let (last_event_at, last_event_source) = lane_last_event(lane);
    let usage = lane.effective_usage();
    facts.superseded_by = facts.superseded_by.or(lane.superseded_by);
    facts.waiting_for = facts.waiting_for.or_else(|| {
        wait.map(|wait| wait.waiting_for.description()).or_else(|| {
            (host_artifacts && matches!(&lane.state, run::AttemptState::Starting { .. }))
                .then(|| "launch preparation".to_owned())
        })
    });
    facts.lane_class = wait
        .map(|wait| wait.lane_class.as_str().to_owned())
        .or(facts.lane_class);
    facts.last_event_at = Some(last_event_at);
    facts.last_event_source = Some(last_event_source);
    facts.stale = facts.presence.and_then(|presence| match presence {
        provenant_records::wire::LanePresence::Live => Some(false),
        provenant_records::wire::LanePresence::Unattended
        | provenant_records::wire::LanePresence::Settling => Some(true),
        provenant_records::wire::LanePresence::Unknown => None,
    });
    facts.stalled = stalled_projection(lane, now_wall, last_event_source, facts.presence);
    facts.overdue = now_wall.map(|now| run::overdue_at(lane, now));
    facts.attempt_directory = path_visible
        .then(|| root.join("attempts").join(lane.attempt_id.to_string()))
        .and_then(|path| provenant_records::StructuredPathWire::from_path(&path).ok())
        .or(facts.attempt_directory);
    facts.result_path = if path_visible && lane.result.is_some() {
        Some(artifact(root, lane, "result.md"))
            .and_then(|path| provenant_records::StructuredPathWire::from_path(&path).ok())
    } else {
        None
    }
    .or(facts.result_path);
    facts.cache_read_share = provenant_routing::cache_read_share(
        usage.tokens.input,
        usage.tokens.cache_read,
        usage.tokens.cache_write,
    );

    let mut projected = provenant_records::wire::LaneRow::project(lane, facts);
    if let run::AttemptState::Terminal {
        cause: Some(run::CauseKind::LaunchHandoffRefused),
        reason: Some(reason),
        ..
    } = &lane.state
    {
        projected.reason = Some(format!(
            "{}; inspect the cause and retry the lane",
            provenant_core::bounded_line(reason, 256)
        ));
    }
    projected
}

pub fn normalise_lane_wait_reason(projected: &mut provenant_records::wire::LaneRow) {
    if projected.reason == projected.waiting_for {
        projected.reason = projected.waiting_for.as_deref().map(full_wait_reason);
    }
}

/// Where a projection gets writer presence. Bundled so a new evidence source
/// does not grow `project_lane_inner`'s argument list: the host's own census,
/// no observation at all, or a peer's relayed observation.
struct PresenceEvidence<'a> {
    /// This host's census result; `Err(())` records that it was unavailable.
    census: Option<std::result::Result<&'a provenant_supervisor::census::Census, ()>>,
    /// An unobserved running attempt reads `unknown`, not absent.
    unknown_when_unobserved: bool,
    /// The owner's own observation, relayed with a peer's status result.
    relayed: Option<provenant_records::wire::LanePresence>,
}

fn project_lane_inner(
    lane: &run::AttemptRecord,
    waits: &[run::LaneWait],
    root: &Path,
    now_wall: Option<WallTime>,
    host: (HostView, &[provenant_os::admission::HeldInfo]),
    evidence: PresenceEvidence<'_>,
) -> provenant_records::wire::LaneRow {
    let PresenceEvidence {
        census,
        unknown_when_unobserved,
        relayed,
    } = evidence;
    let (view, lane_holders) = host;
    let host_artifacts = view.projects_host_artifacts();
    let presence = if !view.observes_presence() {
        relayed.or_else(|| {
            (unknown_when_unobserved && matches!(lane.state, run::AttemptState::Running { .. }))
                .then_some(provenant_records::wire::LanePresence::Unknown)
        })
    } else {
        let observed = match census {
            Some(Ok(census)) => run::attempt_presence_with_census(root, lane, census),
            Some(Err(())) => run::attempt_presence_with_unavailable_census(root, lane),
            None => run::attempt_presence(root, lane),
        };
        observed.map(|presence| match presence {
            run::AttemptPresence::Live => provenant_records::wire::LanePresence::Live,
            run::AttemptPresence::Unattended => provenant_records::wire::LanePresence::Unattended,
            run::AttemptPresence::Unknown => provenant_records::wire::LanePresence::Unknown,
            run::AttemptPresence::Settling => provenant_records::wire::LanePresence::Settling,
        })
    };
    let wait = waits.iter().find(|wait| wait.attempt_id == lane.attempt_id);
    let admission_wait =
        if host_artifacts && matches!(lane.state, run::AttemptState::Running { .. }) {
            lane.write_grants.iter().find_map(|grant| {
                if grant.source == provenant_records::run::WriteSource::Scratch
                    && let Ok(path) = grant.path.to_path_buf()
                {
                    return provenant_os::admission::lane_waiters(&path)
                        .into_iter()
                        .next();
                }
                None
            })
        } else {
            None
        };
    // The shim records the masked argv before publishing a wait or hold. A
    // lane that is waiting names the command it waits to run; a lane that owns
    // the slot names the command it is running now.
    let waiting_command = admission_wait
        .as_ref()
        .and_then(|wait_info| wait_info.command.clone());
    let holding_command = || {
        let attempt = lane.attempt_id.to_string();
        lane_holders
            .iter()
            .find(|holder| holder.attempt_id.as_deref() == Some(attempt.as_str()))
            .and_then(|holder| holder.command.clone())
    };
    let child_command = host_artifacts
        .then(|| waiting_command.clone().or_else(holding_command))
        .flatten();
    let admission_waiting_for = admission_wait.as_ref().map(|wait_info| {
        let now_sec = now_wall.map_or_else(
            || {
                use provenant_core::Clock;
                provenant_os::clock::SystemClock::new()
                    .unix_seconds()
                    .max(0) as u64
            },
            |w| w.unix_seconds().max(0) as u64,
        );
        let elapsed = now_sec.saturating_sub(wait_info.start_unix_seconds);
        let mut holders = provenant_os::admission::host_holders(root, &wait_info.class);
        for holder in lane_holders.iter().filter(|h| h.class == wait_info.class) {
            if !holders
                .iter()
                .any(|known| known.pid == holder.pid && known.slot == holder.slot)
            {
                holders.push(holder.clone());
            }
        }
        if holders.is_empty() {
            format!("waiting for a host {} slot ({}s)", wait_info.class, elapsed)
        } else {
            let holders_desc = holders
                .iter()
                .map(admission_holder_description)
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "waiting for a host {} slot ({}s; held by {})",
                wait_info.class, elapsed, holders_desc
            )
        }
    });
    let path_visible = view.observes_presence();
    let transcript = lane
        .applied_route
        .as_ref()
        .and_then(|route| route.provider.as_deref())
        .zip(lane.session.as_deref())
        .map(|(adapter, session)| {
            let attempt = artifact(root, lane, "");
            let path = host_artifacts
                .then(|| run::locate_transcript(&attempt, session, &lane.write_grants))
                .flatten()
                .map(|path| attempt.join(path));
            provenant_records::wire::LaneTranscript {
                adapter: adapter.to_owned(),
                session: session.to_owned(),
                path: path
                    .and_then(|path| provenant_records::StructuredPathWire::from_path(&path).ok()),
            }
        });
    let retained = (host_artifacts
        && lane.settlement_receipts.as_ref().is_some_and(|receipts| {
            matches!(
                receipts.git_import,
                run::EffectDisposition::Failed {
                    retryable: false,
                    ..
                }
            )
        }))
    .then(|| run::retained_git(root, lane).ok())
    .flatten();
    let mut projected = project_lane_with_loaded_facts(
        lane,
        wait,
        root,
        now_wall,
        path_visible,
        host_artifacts,
        provenant_records::wire::LaneProjectionFacts {
            superseded_by: lane.superseded_by,
            git_import_head: retained
                .as_ref()
                .and_then(|git| git.head)
                .or(lane.head)
                .map(|head| head.to_string()),
            retained_git_objects: retained
                .and_then(|git| git.objects)
                .and_then(|path| provenant_records::StructuredPathWire::from_path(&path).ok()),
            waiting_for: admission_waiting_for,
            child_command,
            presence,
            transcript,
            payload_evicted: host_artifacts
                && artifact(
                    root,
                    lane,
                    provenant_records::AttemptFile::PayloadEvicted.name(),
                )
                .exists(),
            ..Default::default()
        },
    );
    if host_artifacts
        && let Some(releasing) =
            run::release_progress(root, lane, census.and_then(|census| census.ok()), now_wall)
    {
        let outcome = state_and_reason(&lane.state).0;
        projected.reason = Some(match projected.reason.take() {
            Some(reason) => format!("{outcome}; {releasing}; {reason}"),
            None => format!("{outcome}; {releasing}"),
        });
    }
    if host_artifacts && let Some(blocked) = run::settlement::diagnostic_for(root, lane, now_wall) {
        projected.reason = Some(match projected.reason.take() {
            Some(reason) => format!("{reason}; {blocked}"),
            None => blocked,
        });
    }
    normalise_lane_wait_reason(&mut projected);
    projected
}

/// A read-only page for the hook. Emit each record before reading the next so
/// a timed-out child still leaves complete, bounded records in its output.
/// Bounded session inventory moved from the retired `lanes` command to `status`.
pub fn status_session_stream(
    command: crate::Status,
    edge: &Edge<'_>,
    deadline: provenant_core::Deadline,
    out: &mut dyn std::io::Write,
) -> Reply {
    let result = session_inventory_page(
        command.all,
        command.limit,
        command.cursor.unwrap_or(0),
        edge,
        deadline,
        &mut |line| {
            out.write_all(line.as_bytes())
                .and_then(|_| out.flush())
                .map_err(|_| {
                    Fail::new(
                        Status::Error,
                        ErrorKind::Io,
                        "cannot write session attempt stream",
                    )
                })
        },
    );
    let mut response = reply("status", result);
    response.read_only = true;
    response
}

fn session_inventory_page(
    all: bool,
    limit: u64,
    after: u64,
    edge: &Edge<'_>,
    deadline: provenant_core::Deadline,
    out: &mut dyn FnMut(&str) -> Result<(), Fail>,
) -> Result<(Value, String), Fail> {
    if !(1..=run::LANE_PAGE_MAX).contains(&limit) {
        return Err(Fail::new(
            Status::Invalid,
            ErrorKind::Invalid,
            format!(
                "--limit must be between 1 and {}; use --cursor to read the next page",
                run::LANE_PAGE_MAX
            ),
        ));
    }
    let clock = SystemClock::new();
    let open_budget = status_stream_budget(deadline, clock.mono_now())?;
    let cancel = CancelToken::new();
    let call = request(&clock, &cancel)?;
    let (context, store) = open_read_only_within(edge, &call, open_budget)?;
    status_stream_budget(deadline, clock.mono_now())?;
    let Some(store) = store else {
        status_stream_budget(deadline, clock.mono_now())?;
        out("{\"total\":0,\"next\":null}\n")?;
        status_stream_budget(deadline, clock.mono_now())?;
        return Ok((json!({}), String::new()));
    };
    let session = Session {
        store,
        context,
        chair: None,
    };
    // Initialise only after the page header and only for a live row.
    let mut census = None;
    let mut query = lane_query(all, limit, after);
    query.newest_first = all;
    let mut failed = false;
    let timed_out = std::cell::Cell::new(false);
    let page = session.store.lanes_streaming_with_budget(
        &query,
        &call,
        || match status_stream_budget(deadline, clock.mono_now()) {
            Ok(remaining) => remaining,
            Err(_) => {
                timed_out.set(true);
                cancel.cancel();
                Duration::ZERO
            }
        },
        |total, entry, next| {
            if failed || timed_out.get() {
                return;
            }
            if status_stream_budget(deadline, clock.mono_now()).is_err() {
                timed_out.set(true);
                cancel.cancel();
                return;
            }
        let event = match entry {
            None => json!({"total": total, "next": next}),
            Some(run::LaneStreamEntry::Unreadable(cursor, id, key, terminal, error)) => json!({
                "cursor": cursor,
                "lane": {"key": key, "attempt_id": id, "state": "unreadable", "terminal": terminal, "reason": error.to_string()}
            }),
            // The settled digest filters non-terminal rows. Advance its cursor
            // without opening host evidence or delaying later settled rows.
            Some(run::LaneStreamEntry::Lane(cursor, lane)) if all && !matches!(lane.state, run::AttemptState::Terminal { .. }) => {
                let projected = project_lane_with_census(
                    lane,
                    &[],
                    session.context.state_root.as_path(),
                    clock.wall_now().ok(),
                    false,
                    Err(()),
                );
                json!({"cursor": cursor, "lane": {
                    "key": lane.key, "attempt_id": lane.attempt_id,
                    "state": projected.state, "reason": projected.reason, "finished_at": null,
                    "requested_route": lane.requested_route, "applied_route": lane.applied_route,
                    "delivery": lane.delivery,
                }})
            }
            Some(run::LaneStreamEntry::Lane(cursor, lane)) => {
                if !matches!(lane.state, run::AttemptState::Terminal { .. }) && census.is_none() {
                    census = Some(provenant_supervisor::census::ProcessObserver::census(
                        &provenant_supervisor::census::SystemProcessObserver,
                        provenant_supervisor::census::MAX_CENSUS_ENTRIES,
                    ).ok());
                }
                let waits = if all {
                    Vec::new()
                } else {
                    session.store.lane_waits(std::slice::from_ref(lane), &call)
                };
                let projected = project_lane_with_census(
                    lane,
                    &waits,
                    session.context.state_root.as_path(),
                    clock.wall_now().ok(),
                    lane.superseded_by.is_none(),
                    census.as_ref().and_then(Option::as_ref).ok_or(()),
                );
                let state = projected.state;
                let reason = projected.reason;
                let finished = match &lane.state {
                    run::AttemptState::Terminal { finished_at, .. } => Some(*finished_at),
                    _ => None,
                };
                json!({"cursor": cursor, "lane": {
                    "key": lane.key, "attempt_id": lane.attempt_id,
                    "state": state, "reason": reason, "finished_at": finished,
                    "requested_route": lane.requested_route, "applied_route": lane.applied_route,
                    "delivery": lane.delivery,
                }})
            }
        };
        if status_stream_budget(deadline, clock.mono_now()).is_err() {
            timed_out.set(true);
            cancel.cancel();
        } else {
            failed = out(&format!("{event}\n")).is_err();
        }
        },
    );
    if timed_out.get() || status_stream_budget(deadline, clock.mono_now()).is_err() {
        return Err(status_stream_timeout());
    }
    page?;
    if failed {
        return Err(Fail::new(
            Status::Error,
            ErrorKind::Io,
            "cannot write session lane stream",
        ));
    }
    Ok((json!({}), String::new()))
}

fn status_stream_budget(
    deadline: provenant_core::Deadline,
    now: provenant_core::MonoTime,
) -> Result<Duration, Fail> {
    let remaining = deadline.remaining(now).as_micros();
    if remaining == 0 {
        Err(status_stream_timeout())
    } else {
        Ok(Duration::from_micros(remaining))
    }
}

fn status_stream_timeout() -> Fail {
    Fail::new(
        Status::Error,
        ErrorKind::Timeout,
        "status session stream deadline expired",
    )
}

/// What a pull request body needs from one local attempt's own record.
#[derive(Debug, Clone, Serialize)]
pub struct AttemptFacts {
    pub attempt_id: AttemptId,
    pub state: String,
    pub exit_code: Option<i64>,
    /// `adapter/model@effort`, as the attempt ran.
    pub route: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    pub head: Option<provenant_core::GitOid>,
    /// The branch the attempt's host delivery pushed.
    pub branch: Option<String>,
    pub delivery_id: Option<DeliveryId>,
    /// The attempt's receipt directory, relative to the state root.
    pub receipt_path: String,
    /// The attempt's delivery receipt: risk tier and review attempts.
    pub risk: Option<String>,
    pub reviews: Vec<AttemptId>,
}

pub(super) fn route_label(record: &run::AttemptRecord) -> String {
    let ran = record
        .observed_route
        .as_ref()
        .or(record.applied_route.as_ref())
        .or(record.resolved_route.as_ref());
    if let run::RequestedRoute::Adapter { provider, name, .. } = &record.requested_route {
        return format!("{provider}:{name}");
    }
    let (requested_model, requested_effort) = match &record.requested_route {
        run::RequestedRoute::Adapter { .. } => (None, None),
        run::RequestedRoute::Model { model, effort, .. } => (Some(model.clone()), effort.clone()),
        run::RequestedRoute::Named { effort, .. } | run::RequestedRoute::Review { effort, .. } => {
            (None, effort.clone())
        }
    };
    let model = ran
        .and_then(|route| route.model.as_deref())
        .or(requested_model.as_deref());
    let provider = ran
        .filter(|route| route.model.is_some())
        .and_then(|route| route.provider.as_deref());
    let effort = ran
        .and_then(|route| route.effort.as_deref())
        .or(requested_effort.as_deref());
    run::route_label(provider, model, effort).unwrap_or_else(|| "unresolved".into())
}

/// Receipt facts shared by explicit PR opening and graph delivery. Workflow
/// review receipts, when present, are added by the caller that owns that store.
pub fn recorded_attempt_facts(record: &run::AttemptRecord) -> AttemptFacts {
    let lane = project_lane(record, &[], Path::new("/"), None, false);
    let state = lane.state;
    let exit_code = lane.exit_code;
    AttemptFacts {
        attempt_id: record.attempt_id,
        state,
        exit_code,
        route: route_label(record),
        role: record
            .context
            .as_ref()
            .and_then(|context| context.role.clone()),
        verdict: None,
        head: record
            .head
            .or_else(|| record.delivery.as_ref().and_then(|d| d.head)),
        branch: record.delivery.as_ref().map(|d| d.branch.clone()),
        delivery_id: record.delivery_id,
        receipt_path: format!("attempts/{}", record.attempt_id),
        risk: None,
        reviews: Vec::new(),
    }
}

/// The recorded facts of local attempts, for the pull request body. An attempt
/// that ran on a peer is `NOT_FOUND` here: its record lives on that host.
pub fn attempt_facts(edge: &Edge<'_>, targets: &[Target]) -> Result<Vec<AttemptFacts>, Fail> {
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = request(&clock, &cancel)?;
    let resolved = targets
        .iter()
        .map(|target| key::resolve_target(edge, target, crate::Want::Attempt { settled: true }))
        .collect::<Result<Vec<_>, _>>()?;
    let session = read_session(edge, &call)?;
    resolved
        .iter()
        .map(|resolved| {
            let id = key::local_attempt(&session, resolved, &call)?;
            facts_of(&session, id, &call)
        })
        .collect()
}

/// The recorded facts of the review attempts a delivery receipt names.
pub fn review_attempt_facts(edge: &Edge<'_>, ids: &[AttemptId]) -> Result<Vec<AttemptFacts>, Fail> {
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = request(&clock, &cancel)?;
    let session = read_session(edge, &call)?;
    ids.iter()
        .map(|id| facts_of(&session, *id, &call))
        .collect()
}

fn read_session(edge: &Edge<'_>, call: &run::Request<'_>) -> Result<Session, Fail> {
    let (context, store) = open_read_only(edge, call)?;
    let store = store.ok_or_else(|| Fail::from(run::RunError::NotFound))?;
    Ok(Session {
        store,
        context,
        chair: None,
    })
}

fn facts_of(
    session: &Session,
    id: AttemptId,
    call: &run::Request<'_>,
) -> Result<AttemptFacts, Fail> {
    let record = session.service().status(id, call)?;
    let (risk, reviews) = match record.delivery_id {
        Some(delivery) => {
            let receipt = provenant_workflow::store::ReceiptStore::new(
                session.context.state_root.clone(),
                session.context.project_id,
                delivery,
            )
            .read()
            .map_err(|error| match error {
                provenant_workflow::store::StoreError::Retired { .. } => {
                    Fail::new(Status::Refused, ErrorKind::Invalid, error.to_string())
                }
                error => Fail::new(Status::Error, ErrorKind::StateCorrupt, error.to_string()),
            })?;
            match receipt {
                Some(receipt) => (
                    serde_json::to_value(receipt.risk().tier())
                        .ok()
                        .and_then(|tier| tier.as_str().map(str::to_owned)),
                    receipt.review_attempts().to_vec(),
                ),
                None => (None, Vec::new()),
            }
        }
        None => (None, Vec::new()),
    };
    let mut facts = recorded_attempt_facts(&record);
    facts.risk = risk;
    facts.reviews = reviews;
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_records::wire::LastEventSource;

    const ID: &str = "11111111111111111111111111111111";

    #[test]
    fn status_stream_budget_shrinks_with_the_invocation_deadline() {
        let deadline =
            provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(12_000_000));
        assert_eq!(
            status_stream_budget(deadline, provenant_core::MonoTime::from_micros(7_000_000))
                .unwrap(),
            Duration::from_secs(5)
        );
        assert_eq!(
            status_stream_budget(deadline, provenant_core::MonoTime::from_micros(12_000_000))
                .unwrap_err()
                .kind,
            ErrorKind::Timeout
        );
    }

    #[test]
    fn expired_session_stream_deadline_returns_timeout_before_store_access() {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let inputs = provenant_test_support::root_inputs(&base).unwrap();
        let roots = inputs
            .resolve(&provenant_os::fs::SystemPathResolver)
            .unwrap();
        let edge = Edge {
            roots: &roots,
            home: &base,
            assets: &base,
            cwd: &base,
        };
        let command = crate::Status {
            common: Default::default(),
            mine: false,
            adoptable: false,
            custody_session: None,
            session_stream: true,
            custody_stream: false,
            targets: Vec::new(),
            all: false,
            limit: 20,
            cursor: None,
        };
        let mut output = Vec::new();
        let reply = status_session_stream(
            command,
            &edge,
            provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(0)),
            &mut output,
        );

        assert_eq!(reply.result.status, Status::Error);
        assert_eq!(reply.result.error.as_ref().unwrap().code, "TIMEOUT");
        assert!(output.is_empty());
    }

    /// A running attempt whose only write grant is a lane scratch directory.
    fn running_lane(scratch: &Path) -> run::AttemptRecord {
        let digest = format!("sha256:{}", "ab".repeat(32));
        let mut record: run::AttemptRecord = serde_json::from_value(json!({
            "schema_version": 1,
            "attempt_id": ID,
            "project_id": ID,
            "key": {"project": ID, "graph": "graph", "node": "node", "attempt": 1},
            "attempt_number": 1,
            "revision": 1,
            "generation": 1,
            "requested_route": {"kind": "named", "name": "senior"},
            "authority_digest": digest,
            "queued_at": "2026-10-29T00:00:00.000000Z",
            "state": {"state": "running"},
            "usage": {},
            "read_only_writable": [],
            "protected_paths": [],
            "trace": {},
            "prompt": {
                "path": {"encoding": "utf8", "path": "prompt.md"},
                "digest": digest,
                "bytes": 0,
                "complete": true,
                "redacted": false
            }
        }))
        .expect("running attempt fixture");
        record.write_grants.push(run::WriteGrantRecord {
            extra: Default::default(),
            source: provenant_records::run::WriteSource::Scratch,
            path: provenant_records::AbsolutePath::new(scratch).expect("scratch path"),
            scope: provenant_records::run::PathScope::Subtree,
        });
        record
    }

    // Spec: docs/specs/cli.md#status-selection
    #[test]
    fn project_lane_inner_keeps_peer_paths_and_limits_host_observation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let scratch = temp.path().join("scratch");
        std::fs::create_dir_all(scratch.join(provenant_os::admission::SHIM_DIRECTORY))
            .expect("shim directory");
        let _waiting = provenant_os::admission::mark_waiting_with_command(
            &scratch,
            "build",
            43,
            Some(ID),
            Some("cargo test --locked".into()),
        )
        .expect("waiting marker");
        let lane = running_lane(&scratch);

        let host = project_lane_with_census(&lane, &[], temp.path(), None, true, Err(()));
        assert!(host.attempt_directory.is_some(), "{host:?}");
        assert_eq!(host.child_command.as_deref(), Some("cargo test --locked"));

        let peer = project_lane_presence_only(&lane, temp.path(), None);
        assert!(peer.attempt_directory.is_some(), "{peer:?}");
        assert!(peer.child_command.is_none(), "{peer:?}");
    }

    // Spec: docs/specs/cli.md#status-selection
    #[test]
    fn admission_wait_and_hold_commands_resolve_for_waiting_and_holding_lanes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let waiting_scratch = temp.path().join("waiting");
        std::fs::create_dir_all(waiting_scratch.join(provenant_os::admission::SHIM_DIRECTORY))
            .expect("shim directory");
        let _waiting = provenant_os::admission::mark_waiting_with_command(
            &waiting_scratch,
            "build",
            43,
            Some(ID),
            Some("cargo test --locked".into()),
        )
        .expect("waiting marker");
        let waiter = running_lane(&waiting_scratch);
        let waiting = project_lane_with_census(&waiter, &[], temp.path(), None, true, Err(()));
        assert_eq!(
            waiting.child_command.as_deref(),
            Some("cargo test --locked"),
            "{waiting:?}"
        );
        assert!(
            waiting
                .waiting_for
                .as_deref()
                .is_some_and(|reason| reason.contains("host build slot")),
            "{waiting:?}"
        );

        let holding_scratch = temp.path().join("holding");
        std::fs::create_dir_all(holding_scratch.join(provenant_os::admission::SHIM_DIRECTORY))
            .expect("shim directory");
        let holder_record = running_lane(&holding_scratch);
        let holders = [provenant_os::admission::HeldInfo {
            class: "build".into(),
            slot: 2,
            pid: 42,
            start_unix_seconds: 0,
            attempt_id: Some(ID.into()),
            lane: None,
            command: Some("cargo build --release".into()),
        }];
        let holding = project_lane_with_admission(
            &holder_record,
            &[],
            temp.path(),
            None,
            true,
            Err(()),
            &holders,
        );
        assert_eq!(
            holding.child_command.as_deref(),
            Some("cargo build --release"),
            "{holding:?}"
        );
    }

    // Spec: docs/specs/cli.md#status-selection
    #[test]
    fn last_event_source_names_which_fallback_supplied_the_time() {
        let temp = tempfile::tempdir().expect("tempdir");
        let scratch = temp.path().join("scratch");
        let mut lane = running_lane(&scratch);
        lane.last_output_at = Some(WallTime::from_micros(2_000_000).expect("output time"));
        lane.started_at = Some(WallTime::from_micros(1_000_000).expect("start time"));
        let output = project_lane(&lane, &[], temp.path(), None, false);
        assert_eq!(output.last_event_source, Some(LastEventSource::Output));

        lane.last_output_at = None;
        let started = project_lane(&lane, &[], temp.path(), None, false);
        assert_eq!(started.last_event_source, Some(LastEventSource::Started));

        lane.started_at = None;
        let queued = project_lane(&lane, &[], temp.path(), None, false);
        assert_eq!(queued.last_event_source, Some(LastEventSource::Queued));
    }

    #[test]
    // Spec: docs/specs/cli.md#status-selection
    fn status_stall_requires_output_age_and_live_presence() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut lane = running_lane(&temp.path().join("scratch"));
        lane.last_output_at = Some(WallTime::from_micros(1_000_000).expect("output time"));
        lane.limits = Some(provenant_records::LaneLimits {
            stall_after_seconds: Some(provenant_records::Limit::new(
                30,
                provenant_records::Layer::Host,
                provenant_records::LimitStrength::Default,
            )),
            ..Default::default()
        });
        let now = WallTime::from_micros(32_000_000).expect("now");
        let live = Some(provenant_records::wire::LanePresence::Live);
        assert_eq!(
            super::stalled_projection(&lane, Some(now), LastEventSource::Output, live),
            Some(true)
        );
        // A provider that has never emitted output is measured from start.
        lane.last_output_at = None;
        lane.started_at = Some(WallTime::from_micros(1_000_000).expect("start time"));
        assert_eq!(
            super::stalled_projection(&lane, Some(now), LastEventSource::Started, live),
            Some(true)
        );
        assert_eq!(
            super::stalled_projection(&lane, Some(now), LastEventSource::Queued, live),
            None
        );
        // A writer whose presence is unknown is not called silent.
        assert_eq!(
            super::stalled_projection(&lane, Some(now), LastEventSource::Output, None),
            None
        );
    }

    // Spec: docs/specs/lane-contracts.md#result-projection
    #[test]
    fn status_full_summary_renders_facts_before_claims() {
        let row = json!({
            "kind": "attempt",
            "attempt_id": ID,
            "head": "abc123",
            "exit_code": null,
            "handoff": {"Ok": {
                "schema_version": 2, "status": "done", "note": "finished",
                "remaining": [], "decisions": [], "verify": ["ran tests"]
            }}
        });
        let text = status_full_summary(&row, ID.parse().unwrap());
        let facts = text.find("host facts").expect("facts header");
        let claims = text.find("lane claims").expect("claims header");
        assert!(facts < claims, "{text}");
        assert!(text.contains("verify: ran tests"), "{text}");
    }
}
