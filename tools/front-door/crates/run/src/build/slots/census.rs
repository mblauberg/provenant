use super::{JobMarker, JobMarkerState};
use provenant_supervisor::census::{
    Census, MAX_CENSUS_ENTRIES, ProcessIdentity, ProcessObservation, ProcessObserver,
    SystemProcessObserver,
};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static SYSTEM_WORKERS: provenant_confinement::worktrees::SystemWorkerObserver =
    provenant_confinement::worktrees::SystemWorkerObserver;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ScopedOccupancy {
    Clear,
    Occupied(Vec<i64>),
    Unknown(String),
}

trait ScopedOccupancyObserver {
    fn observe_scope(&self) -> io::Result<ScopedOccupancy>;
}

/// A policy-aware occupancy query for one slot root. The shared host census
/// may be partial when unrelated processes deny inspection; this query decides
/// whether those gaps could affect the slot's files.
pub(super) struct ScopedCensus<'a> {
    observer: &'a dyn ProcessObserver,
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    policy:
        OnceLock<Result<provenant_confinement::worktrees::CensusPolicyWorkers<'static>, String>>,
}

impl<'a> ScopedCensus<'a> {
    pub(super) fn new(
        home: &Path,
        state: &Path,
        root: &Path,
        observer: &'a dyn ProcessObserver,
    ) -> Self {
        Self {
            observer,
            root: root.to_path_buf(),
            home: home.to_path_buf(),
            state: state.to_path_buf(),
            policy: OnceLock::new(),
        }
    }

    fn policy(
        &self,
    ) -> io::Result<&provenant_confinement::worktrees::CensusPolicyWorkers<'static>> {
        let policy = self.policy.get_or_init(|| {
            let mut inputs = provenant_core::RootInputs::new(self.home.clone(), self.root.clone());
            inputs.state_dir = Some(self.state.clone());
            let roots = inputs
                .resolve(&provenant_os::fs::SystemPathResolver)
                .map_err(|error| error.to_string())?;
            provenant_confinement::worktrees::CensusPolicyWorkers::from_roots(
                &SYSTEM_WORKERS,
                &roots,
            )
            .map_err(|error| error.to_string())
        });
        policy
            .as_ref()
            .map_err(|detail| io::Error::other(detail.clone()))
    }
}

impl ScopedOccupancyObserver for ScopedCensus<'_> {
    fn observe_scope(&self) -> io::Result<ScopedOccupancy> {
        use provenant_confinement::worktrees::{Occupancy, WorkerObserver};

        let evidence = self
            .policy()?
            .observe_evidence(std::slice::from_ref(&self.root), false);
        let Some(state) = evidence.states.get(&self.root) else {
            return Ok(ScopedOccupancy::Unknown(
                "scoped census did not return the slot root".into(),
            ));
        };
        match state {
            Occupancy::Available => Ok(ScopedOccupancy::Clear),
            Occupancy::Unknown { evidence, .. } => Ok(ScopedOccupancy::Unknown(evidence.clone())),
            Occupancy::Held => Ok(ScopedOccupancy::Unknown(
                "slot root has retained writer custody".into(),
            )),
            Occupancy::Observed { process } => {
                let mut pids = BTreeSet::new();
                if let Some(holder) = evidence.holders.get(&self.root) {
                    pids.insert(holder.pid);
                }
                if let Some(holders) = evidence.held.get(&self.root) {
                    pids.extend(holders.iter().map(|holder| holder.pid));
                }
                if let Some(process) = process {
                    pids.insert(process.pid);
                }
                if pids.is_empty() {
                    Ok(ScopedOccupancy::Unknown(
                        "slot root is occupied but no process identity was retained".into(),
                    ))
                } else {
                    Ok(ScopedOccupancy::Occupied(pids.into_iter().collect()))
                }
            }
        }
    }
}

/// Return group members from known identities, using root-scoped policy only
/// when the whole-host listing is incomplete. Unknown or foreign occupants of
/// the slot root still prevent cleanup.
fn group_members_from_census(
    marker: &JobMarker,
    boot: &str,
    session_id: i64,
    census: &Census,
    observer: &dyn ProcessObserver,
    scoped: &dyn ScopedOccupancyObserver,
) -> io::Result<Vec<ProcessIdentity>> {
    let mut members = Vec::new();
    for fact in census.facts().filter(|fact| {
        !fact.zombie
            && fact.identity.boot == boot
            && fact.identity.group_id == i64::from(marker.pgid)
            && fact.identity.session_id == session_id
    }) {
        if fact.identity.pid == i64::from(marker.pid)
            && fact.identity.native_start != marker.start_time
        {
            // The leader PID was reused. Its group cannot be the recorded one.
            return Ok(Vec::new());
        }
        members.push(fact.identity.clone());
    }
    if census.is_complete() {
        return Ok(members);
    }

    match scoped.observe_scope()? {
        ScopedOccupancy::Clear => Ok(members),
        ScopedOccupancy::Unknown(detail) => Err(io::Error::other(format!(
            "incomplete process census leaves slot occupancy unknown: {detail}"
        ))),
        ScopedOccupancy::Occupied(pids) => {
            for pid in pids {
                match observer.observe(pid) {
                    ProcessObservation::Present(fact)
                        if fact.identity.boot == boot
                            && fact.identity.group_id == i64::from(marker.pgid)
                            && fact.identity.session_id == session_id =>
                    {
                        if fact.identity.pid == i64::from(marker.pid)
                            && fact.identity.native_start != marker.start_time
                        {
                            return Ok(Vec::new());
                        }
                        if !members
                            .iter()
                            .any(|member| same_identity(member, &fact.identity))
                        {
                            members.push(fact.identity);
                        }
                    }
                    ProcessObservation::Absent => {}
                    ProcessObservation::Present(_) => {
                        return Err(io::Error::other(
                            "incomplete process census found a foreign slot-root occupant",
                        ));
                    }
                    ProcessObservation::Unknown(_) => {
                        return Err(io::Error::other(
                            "incomplete process census could not verify a slot-root occupant",
                        ));
                    }
                }
            }
            Ok(members)
        }
    }
}

fn same_identity(left: &ProcessIdentity, right: &ProcessIdentity) -> bool {
    left.boot == right.boot
        && left.pid == right.pid
        && left.native_start == right.native_start
        && left.group_id == right.group_id
        && left.session_id == right.session_id
}

fn group_members(marker: &JobMarker, scoped: &ScopedCensus) -> io::Result<Vec<ProcessIdentity>> {
    let observer = scoped.observer;
    let current_boot = observer.boot_identity().map_err(io::Error::other)?;
    if !marker.boot.is_empty() && marker.boot != current_boot {
        return Ok(Vec::new());
    }
    let leader = observer.observe(i64::from(marker.pid));
    let (boot, session_id) = match leader {
        ProcessObservation::Present(fact)
            if fact.identity.native_start == marker.start_time
                && fact.identity.group_id == i64::from(marker.pgid)
                && (marker.boot.is_empty() || fact.identity.boot == marker.boot)
                && (marker.session_id <= 0 || fact.identity.session_id == marker.session_id) =>
        {
            (fact.identity.boot, fact.identity.session_id)
        }
        ProcessObservation::Present(fact) if fact.identity.native_start != marker.start_time => {
            // The leader PID has been reused. Its group cannot be the recorded
            // group, so do not signal the newly allocated identity.
            return Ok(Vec::new());
        }
        ProcessObservation::Present(_) => {
            return Err(io::Error::other(
                "job marker leader no longer matches its recorded group",
            ));
        }
        ProcessObservation::Absent => {
            if marker.boot.is_empty() || marker.session_id <= 0 {
                return Err(io::Error::other(
                    "job marker lacks group identity after leader exit",
                ));
            }
            if marker.boot != current_boot {
                return Ok(Vec::new());
            }
            let census = observer
                .census(MAX_CENSUS_ENTRIES)
                .map_err(io::Error::other)?;
            let members = group_members_from_census(
                marker,
                &marker.boot,
                marker.session_id,
                &census,
                observer,
                scoped,
            )?;
            if !members.is_empty() {
                return Err(io::Error::other(
                    "build leader exited without a recorded matching descendant identity",
                ));
            }
            return Ok(Vec::new());
        }
        ProcessObservation::Unknown(_) => {
            return Err(io::Error::other(
                "could not verify the recorded job process identity",
            ));
        }
    };
    if boot != current_boot || session_id <= 0 {
        return Ok(Vec::new());
    }
    let census = observer
        .census(MAX_CENSUS_ENTRIES)
        .map_err(io::Error::other)?;
    group_members_from_census(marker, &boot, session_id, &census, observer, scoped)
}

/// Reobserve a group only after its original leader and members were verified
/// before TERM. The caller compares these rows with that saved identity set.
fn group_members_after_signal(
    marker: &JobMarker,
    scoped: &ScopedCensus,
) -> io::Result<Vec<ProcessIdentity>> {
    let observer = scoped.observer;
    let current_boot = observer.boot_identity().map_err(io::Error::other)?;
    if marker.boot != current_boot || marker.session_id <= 0 {
        return Ok(Vec::new());
    }
    match observer.observe(i64::from(marker.pid)) {
        ProcessObservation::Present(fact) if fact.identity.native_start != marker.start_time => {
            // Census the recorded group: verified descendants may outlive the leader.
        }
        ProcessObservation::Present(fact)
            if fact.identity.boot != marker.boot
                || fact.identity.group_id != i64::from(marker.pgid)
                || fact.identity.session_id != marker.session_id =>
        {
            return Err(io::Error::other(
                "job marker leader changed group identity during cleanup",
            ));
        }
        ProcessObservation::Present(_) | ProcessObservation::Absent => {}
        ProcessObservation::Unknown(_) => {
            // The scoped census below can still establish whether the slot is clear.
        }
    }
    let census = observer
        .census(MAX_CENSUS_ENTRIES)
        .map_err(io::Error::other)?;
    group_members_from_census(
        marker,
        &marker.boot,
        marker.session_id,
        &census,
        observer,
        scoped,
    )
}

fn remaining_recorded_members(
    marker: &JobMarker,
    observed: &[ProcessIdentity],
    scoped: &ScopedCensus,
) -> io::Result<(bool, bool)> {
    let current = group_members_after_signal(marker, scoped)?;
    let known = current
        .iter()
        .any(|member| observed.iter().any(|before| same_identity(before, member)));
    let unknown = current
        .iter()
        .any(|member| !observed.iter().any(|before| same_identity(before, member)));
    Ok((known, unknown))
}

pub(super) fn terminate_recorded_group(
    marker: &JobMarker,
    scoped: &ScopedCensus,
) -> io::Result<bool> {
    use provenant_core::{Clock, MonoTime};

    let clock = provenant_os::clock::SystemClock::new();
    let observed = group_members(marker, scoped)?;
    if observed.is_empty() {
        return Ok(false);
    }
    let _ = provenant_os::pid::signal_process_group(
        i64::from(marker.pgid),
        provenant_os::pid::ProcessSignal::Terminate,
    )
    .map_err(io::Error::other)?;
    let deadline = MonoTime::from_micros(clock.mono_now().as_micros().saturating_add(5_000_000));
    loop {
        let (known, unknown) = remaining_recorded_members(marker, &observed, scoped)?;
        if unknown {
            return Err(io::Error::other(
                "unobserved process identity appeared in the build group",
            ));
        }
        if !known {
            return Ok(true);
        }
        if clock.mono_now() >= deadline {
            break;
        }
        let _ = clock.wait_until(MonoTime::from_micros(
            clock.mono_now().as_micros().saturating_add(50_000),
        ));
    }
    let (known, unknown) = remaining_recorded_members(marker, &observed, scoped)?;
    if unknown {
        return Err(io::Error::other(
            "unobserved process identity appeared in the build group",
        ));
    }
    if known {
        let _ = provenant_os::pid::signal_process_group(
            i64::from(marker.pgid),
            provenant_os::pid::ProcessSignal::Kill,
        )
        .map_err(io::Error::other)?;
        let kill_deadline =
            MonoTime::from_micros(clock.mono_now().as_micros().saturating_add(1_000_000));
        while clock.mono_now() < kill_deadline {
            let (known, unknown) = remaining_recorded_members(marker, &observed, scoped)?;
            if unknown {
                return Err(io::Error::other(
                    "unobserved process identity appeared in the build group",
                ));
            }
            if !known {
                return Ok(true);
            }
            let _ = clock.wait_until(MonoTime::from_micros(
                clock.mono_now().as_micros().saturating_add(50_000),
            ));
        }
        return Err(io::Error::other("build process group survived SIGKILL"));
    }
    Ok(true)
}

pub(super) fn terminate_untracked_group(
    pid: u32,
    root: &Path,
    home: &Path,
    state: &Path,
) -> io::Result<()> {
    let scoped = ScopedCensus::new(home, state, root, &SystemProcessObserver);
    let identity = match SystemProcessObserver.observe(i64::from(pid)) {
        ProcessObservation::Present(fact) => fact.identity,
        _ => return Err(io::Error::other("spawned process identity unavailable")),
    };
    let marker = JobMarker {
        pid,
        pgid: i32::try_from(pid).map_err(io::Error::other)?,
        start_time: identity.native_start,
        boot: identity.boot,
        session_id: identity.session_id,
        owner: "untracked".into(),
        state: JobMarkerState::Running,
    };
    terminate_recorded_group(&marker, &scoped).map(|_| ())
}

#[cfg(test)]
mod tests;
