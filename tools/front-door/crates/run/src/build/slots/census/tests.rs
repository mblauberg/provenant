use super::{JobMarker, ScopedOccupancy, ScopedOccupancyObserver, group_members_from_census};
use provenant_supervisor::census::{
    Census, CensusError, ObservationIssue, ProcessFact, ProcessIdentity, ProcessObservation,
    ProcessObserver,
};
use std::collections::BTreeMap;
use std::io;

struct Processes(BTreeMap<i64, ProcessObservation>);

impl ProcessObserver for Processes {
    fn boot_identity(&self) -> Result<String, CensusError> {
        Ok("boot".into())
    }

    fn observe(&self, pid: i64) -> ProcessObservation {
        self.0
            .get(&pid)
            .cloned()
            .unwrap_or(ProcessObservation::Absent)
    }

    fn census(&self, _: usize) -> Result<Census, CensusError> {
        unreachable!("the tested decision receives its census")
    }
}

struct Scoped(ScopedOccupancy);

impl ScopedOccupancyObserver for Scoped {
    fn observe_scope(&self) -> io::Result<ScopedOccupancy> {
        Ok(self.0.clone())
    }
}

fn fact(pid: i64, group_id: i64) -> ProcessFact {
    ProcessFact {
        identity: ProcessIdentity {
            boot: "boot".into(),
            pid,
            native_start: u64::try_from(pid).unwrap_or_default(),
            group_id,
            session_id: 3,
        },
        parent_pid: 1,
        zombie: false,
        cpu_micros: None,
        command: Some("build-step".into()),
    }
}

fn marker() -> JobMarker {
    JobMarker {
        pid: 11,
        pgid: 11,
        start_time: 11,
        boot: "boot".into(),
        session_id: 3,
        owner: "test".into(),
        state: super::super::JobMarkerState::Running,
    }
}

fn partial_census() -> Census {
    Census::from_observations(
        [fact(11, 11)],
        [(77, ObservationIssue::PermissionDenied)],
        [],
        true,
        false,
        16,
    )
    .unwrap()
}

#[test]
fn an_incomplete_host_census_uses_clear_slot_occupancy() {
    let census = partial_census();
    assert!(!census.is_complete());
    let processes = Processes(BTreeMap::new());
    let members = group_members_from_census(
        &marker(),
        "boot",
        3,
        &census,
        &processes,
        &Scoped(ScopedOccupancy::Clear),
    )
    .unwrap();
    assert_eq!(members, vec![fact(11, 11).identity]);
}

#[test]
fn an_incomplete_census_keeps_verified_slot_group_occupants() {
    let member = fact(12, 11);
    let processes = Processes(BTreeMap::from([(
        12,
        ProcessObservation::Present(member.clone()),
    )]));
    let members = group_members_from_census(
        &marker(),
        "boot",
        3,
        &partial_census(),
        &processes,
        &Scoped(ScopedOccupancy::Occupied(vec![12])),
    )
    .unwrap();
    assert_eq!(members, vec![fact(11, 11).identity, member.identity]);
}

#[test]
fn an_incomplete_census_still_refuses_unknown_or_foreign_slot_occupancy() {
    let processes = Processes(BTreeMap::from([(
        12,
        ProcessObservation::Present(fact(12, 90)),
    )]));
    for scope in [
        ScopedOccupancy::Unknown("placement unavailable".into()),
        ScopedOccupancy::Occupied(vec![12]),
    ] {
        assert!(
            group_members_from_census(
                &marker(),
                "boot",
                3,
                &partial_census(),
                &processes,
                &Scoped(scope),
            )
            .is_err()
        );
    }
}
