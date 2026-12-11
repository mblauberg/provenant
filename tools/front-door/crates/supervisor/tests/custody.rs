// Integration tests use real time to bound process and filesystem coordination.
#![allow(clippy::disallowed_methods)]

use provenant_records::custody::Scope;
use provenant_test_support::wait_step;

use provenant_core::{AttemptId, CancelToken, WaitBudget};
use provenant_os::{
    clock::SystemClock,
    fs::{Directory, FileHandle, LockMode},
};
use provenant_supervisor::{
    CensusCadence, ChildRegistry, ExitPublisher, GuardianHooks, RegisteredChild,
    census::{Census, CensusError, ProcessIdentity, ProcessObservation, ProcessObserver},
    custody::*,
    fixture,
    machine::StopReason,
};
use std::error::Error;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const S2_CENSUS_GATE_ONCE: &str = "s2-census-gate-once";
const S2_CENSUS_PAUSED: &str = "s2-census-paused";
const S2_CENSUS_RELEASE: &str = "s2-census-release";
const S2_PRODUCTION_SHAPE: &str = "s2-production-shape";
const S2_REFUSE_ADMISSION: &str = "s2-refuse-admission";
const S2_IGNORE_CHILD_REGISTRY: &str = "s2-ignore-child-registry";
const S2_SUPPRESSED_REGISTRY_READ: &str = "s2-registry-suppressed-read";
/// Make the child registry unreadable so settlement refuses escapee signals
/// and retains custody. This replaces the old live-graph-child refusal (#3568).
const S2_UNREADABLE_CHILD_REGISTRY: &str = "s2-unreadable-child-registry";

/// Drive the guardian's census at a short cadence and hold the simulated crash
/// until a complete, durable census is recorded.
const S2_FAST_CENSUS: &str = "s2-fast-census";
/// Seconds the guardian's wall clock jumps forward after launch, as a sleeping
/// host's does while its monotonic clock stands still.
const S2_WALL_JUMP: &str = "s2-wall-jump-seconds";
/// Present once the jump has happened.
const S2_WALL_JUMP_NOW: &str = "s2-wall-jump-now";

struct CensusGateObserver;

struct TrackingPublisher(PathBuf);
impl ExitPublisher for TrackingPublisher {
    fn tracking(
        &self,
        directory: &Directory,
        bytes: &[u8],
    ) -> provenant_supervisor::custody::Result<provenant_os::fs::Publication> {
        if self
            .0
            .join("tracking-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json")
            .is_dir()
        {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.0.join("PROVENANT_STATE_DIR/s2-tracking-failures"))?
                .write_all(b"x")?;
        }
        Ok(directory.atomic_write(
            OsStr::new("reservation.json"),
            ".custody-",
            bytes,
            provenant_os::fs::PublishMode::Replace,
        )?)
    }

    fn publish(
        &self,
        directory: &Directory,
        bytes: &[u8],
    ) -> provenant_supervisor::custody::Result<provenant_os::fs::Publication> {
        Ok(directory.atomic_write(
            OsStr::new("process-exit.json"),
            ".exit-",
            bytes,
            provenant_os::fs::PublishMode::NoReplace,
        )?)
    }
}

// Opt-in observer spy: these calls come from the real guardian driver, not
// from a duplicate of its scheduling predicate.
fn trace_idle_census(kind: u8) -> std::result::Result<(), CensusError> {
    if let Some(root) = std::env::var_os("PROVENANT_STATE_DIR") {
        let path = PathBuf::from(root).join("s2-idle-census-trace");
        if path.is_file() {
            std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .and_then(|mut file| file.write_all(&[kind]))
                .map_err(CensusError::ProcessList)?;
        }
    }
    Ok(())
}

impl ProcessObserver for CensusGateObserver {
    fn boot_identity(&self) -> std::result::Result<String, CensusError> {
        fixture::RecordedBootObserver.boot_identity()
    }

    fn observe(&self, pid: i64) -> ProcessObservation {
        if pid != i64::from(std::process::id())
            && std::env::var_os("PROVENANT_STATE_DIR")
                .is_some_and(|root| PathBuf::from(root).join("s2-provider-exit-first").exists())
        {
            // Hold the guardian at its first post-spawn lookup until the
            // immediate-exit child is a zombie. Darwin reports that as Absent.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match fixture::RecordedBootObserver.observe(pid) {
                    ProcessObservation::Present(fact) if !fact.zombie => {}
                    ProcessObservation::Present(_) | ProcessObservation::Absent => {
                        let Some(state) =
                            std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from)
                        else {
                            return ProcessObservation::Unknown(
                                provenant_supervisor::census::ObservationIssue::Io,
                            );
                        };
                        if std::fs::write(state.join("s2-provider-observed-absent"), b"exited")
                            .is_err()
                        {
                            return ProcessObservation::Unknown(
                                provenant_supervisor::census::ObservationIssue::Io,
                            );
                        }
                        return ProcessObservation::Absent;
                    }
                    other => return other,
                }
                assert!(Instant::now() < deadline, "provider did not exit");
                std::thread::yield_now();
            }
        }
        let mut observation = fixture::RecordedBootObserver.observe(pid);
        if std::env::var_os("PROVENANT_STATE_DIR")
            .is_some_and(|root| PathBuf::from(root).join("s2-constant-cpu").is_file())
            && let ProcessObservation::Present(fact) = &mut observation
        {
            fact.cpu_micros = Some(0);
        }
        observation
    }

    fn live_census(
        &self,
        root: &ProcessIdentity,
        known: &[ProcessIdentity],
        limit: usize,
    ) -> std::result::Result<Option<Census>, CensusError> {
        trace_idle_census(b'L')?;
        let state = std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from);
        if !state
            .as_ref()
            .is_some_and(|path| path.join("s2-live-tree").is_file())
        {
            return Ok(None);
        }
        let result = fixture::RecordedBootObserver.live_census(root, known, limit)?;
        if result.is_some()
            && let Some(state) = state
        {
            std::fs::write(state.join("s2-live-tree-seen"), b"observed")
                .map_err(CensusError::ProcessList)?;
        }
        Ok(result)
    }

    fn census(&self, max_entries: usize) -> std::result::Result<Census, CensusError> {
        trace_idle_census(b'F')?;
        if let Some(root) = std::env::var_os("PROVENANT_STATE_DIR") {
            let counter = PathBuf::from(root).join("s2-census-errors-left");
            if let Ok(bytes) = std::fs::read(&counter) {
                let left: u32 = serde_json::from_slice(&bytes)
                    .map_err(|error| CensusError::ProcessList(io::Error::other(error)))?;
                if left > 0 {
                    std::fs::write(&counter, (left - 1).to_string())
                        .map_err(CensusError::ProcessList)?;
                    return Err(CensusError::ProcessList(io::Error::other(
                        "transient census failure",
                    )));
                }
            }
        }
        // The detached-service case needs a real post-reparent snapshot. A
        // zombie provider alone is insufficient: its child can still name it
        // as parent until the kernel completes reparenting.
        if let Some(state) = std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from)
            && state.join("s2-wait-for-reparent").is_file()
        {
            let deadline = Instant::now() + Duration::from_secs(5);
            let read_pid = |name: &str| -> std::result::Result<i64, CensusError> {
                loop {
                    match std::fs::read_to_string(state.join(name)) {
                        Ok(pid) => {
                            return pid.trim().parse::<i64>().map_err(|error| {
                                CensusError::ProcessList(io::Error::other(error))
                            });
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(CensusError::ProcessList(error)),
                    }
                    if Instant::now() >= deadline {
                        return Err(CensusError::ProcessList(io::Error::other(format!(
                            "fixture did not publish {name}"
                        ))));
                    }
                    std::thread::yield_now();
                }
            };
            let provider_pid = read_pid("s2-detach-provider-pid")?;
            let service_pid = read_pid("s2-detach-service-pid")?;
            if !matches!(self.observe(provider_pid), ProcessObservation::Absent) {
                return Err(CensusError::ProcessList(io::Error::other(
                    "detached provider exit could not be observed",
                )));
            }
            loop {
                let census = fixture::RecordedBootObserver.census(max_entries)?;
                if matches!(
                    census.process(service_pid),
                    provenant_supervisor::census::ProcessLookup::Present(fact)
                        if !fact.zombie && fact.parent_pid != provider_pid
                ) {
                    std::fs::write(state.join("s2-reparent-observed"), b"reparented")
                        .map_err(CensusError::ProcessList)?;
                    return Ok(census);
                }
                if Instant::now() >= deadline {
                    return Err(CensusError::ProcessList(io::Error::other(
                        "detached service was not reparented",
                    )));
                }
                std::thread::yield_now();
            }
        }
        let census = fixture::RecordedBootObserver.census(max_entries)?;
        let census = if std::env::var_os("PROVENANT_STATE_DIR")
            .is_some_and(|root| PathBuf::from(root).join("s2-provider-exit-first").exists())
        {
            // Gate before the authoritative snapshot, not afterward: a
            // snapshot taken while the provider lives can retain a detached
            // service's old parent edge even after observe waits for exit.
            for fact in census
                .facts()
                .filter(|fact| fact.parent_pid == i64::from(std::process::id()) && !fact.zombie)
            {
                let _ = self.observe(fact.identity.pid);
            }
            let census = fixture::RecordedBootObserver.census(max_entries)?;
            // Omit the provider's row even when Linux lists its zombie, so
            // refresh_census must obtain the explicit Absent observation.
            Census::from_observations(
                census
                    .facts()
                    .filter(|fact| fact.parent_pid != i64::from(std::process::id()))
                    .cloned(),
                census
                    .unknown_pids()
                    .iter()
                    .map(|(pid, issue)| (*pid, *issue)),
                [],
                census.is_complete(),
                false,
                max_entries,
            )?
        } else {
            census
        };
        // A live process table can always hold a PID that exits between its
        // verification reads, so `is_complete` is host-dependent. For the
        // guardian-loss proof a complete census is a precondition, not the
        // invariant; when driven at a fast cadence, report the same real facts
        // with the transient unknown PIDs cleared so the census is complete.
        let census = if std::env::var_os("HOME")
            .map(PathBuf::from)
            .is_some_and(|home| home.join(S2_FAST_CENSUS).is_file())
        {
            Census::from_observations(census.facts().cloned(), [], [], true, false, census.bound())?
        } else {
            census
        };
        if let Some(state) = std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from)
            && std::fs::remove_file(state.join("s2-tracking-failure")).is_ok()
        {
            let writer = state
                .parent()
                .ok_or_else(|| CensusError::ProcessList(io::Error::other("missing root")))?
                .join("tracking-writer");
            std::fs::rename(
                writer
                    .join(scope().attempt.to_string())
                    .join("reservation.json"),
                writer.join("reservation.saved"),
            )
            .map_err(CensusError::ProcessList)?;
            std::fs::create_dir(
                writer
                    .join(scope().attempt.to_string())
                    .join("reservation.json"),
            )
            .map_err(CensusError::ProcessList)?;
        }

        let Some(state_dir) = std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from) else {
            return Ok(census);
        };
        if std::fs::remove_file(state_dir.join("s2-census-skip-gate-once")).is_ok() {
            return Ok(census);
        }
        let gate = state_dir.join(S2_CENSUS_GATE_ONCE);
        match std::fs::remove_file(&gate) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(census),
            Err(error) => return Err(CensusError::ProcessList(error)),
        }
        std::fs::write(state_dir.join(S2_CENSUS_PAUSED), b"snapshot captured")
            .map_err(CensusError::ProcessList)?;
        let release = state_dir.join(S2_CENSUS_RELEASE);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if release.is_file() {
                return Ok(census);
            }
            if Instant::now() >= deadline {
                return Err(CensusError::ProcessList(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "fixture census release was not published",
                )));
            }
            std::thread::yield_now();
        }
    }
}

fn scope() -> Scope {
    Scope {
        attempt: AttemptId::from_bytes([2; 16]),
        generation: 1,
    }
}

/// An additive `build` field in launch.json must not change custody recovery.
fn reattach_accepts_launch_records_with_and_without_build(root: &Path) -> Result<()> {
    let requester = provenant_core::ActorId::from_bytes([7; 16]);
    for (name, summary) in [
        (
            "without-build",
            serde_json::json!({"schema_version": 1, "scope": scope(), "requester": requester}),
        ),
        (
            "with-build",
            serde_json::json!({
                "schema_version": 1,
                "scope": scope(),
                "requester": requester,
                "build": {"version": "2.4.1", "source_digest": "3634"},
            }),
        ),
    ] {
        let attempt = root.join(format!("{name}-attempt"));
        std::fs::create_dir(&attempt)?;
        std::fs::write(attempt.join("launch.json"), serde_json::to_vec(&summary)?)?;
        reattach(Directory::open_anchor(&attempt)?, scope())?;
    }
    Ok(())
}

fn writer_is_fenced_after_every_descriptor_closes(root: &Path) -> Result<()> {
    let path = root.join("writer");
    std::fs::create_dir(&path)?;
    let clock = SystemClock::new();
    let token = CancelToken::new();
    let lease = fixture::acquire_writer(
        Directory::open_anchor(&path)?,
        scope(),
        WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
        &token,
        &clock,
    )?;
    assert!(
        path.join(scope().attempt.to_string())
            .join("reservation.json")
            .is_file()
    );
    drop(lease);
    let result = fixture::acquire_writer(
        Directory::open_anchor(&path)?,
        scope(),
        WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
        &token,
        &clock,
    );
    assert!(matches!(result, Err(CustodyError::Fenced)));
    assert!(
        Directory::open_anchor(&path)?
            .metadata_at(OsStr::new("writer.lock"), false)?
            .links
            == 1
    );
    // A lost submitter never handed this Prepared reservation to a guardian.
    // Explicit recovery can clear it without fabricating an exit receipt.
    acquire_recovery(
        Directory::open_anchor(&path)?,
        scope(),
        WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
        &token,
        &clock,
    )?
    .withdraw_prepared()?;
    assert!(
        !path
            .join(scope().attempt.to_string())
            .join("reservation.json")
            .exists()
    );
    let lease = fixture::acquire_writer(
        Directory::open_anchor(&path)?,
        scope(),
        WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
        &token,
        &clock,
    )?;
    lease.withdraw_unlaunched()?;
    let prior_owner = std::fs::read(
        path.join(scope().attempt.to_string())
            .join("ownership.json"),
    )?;
    let next = Scope {
        attempt: AttemptId::from_bytes([4; 16]),
        generation: 1,
    };
    drop(fixture::acquire_writer(
        Directory::open_anchor(&path)?,
        next,
        budget(&clock)?,
        &token,
        &clock,
    )?);
    // Crash after reservation publication, before replacing the reused owner.
    std::fs::write(
        path.join(next.attempt.to_string()).join("ownership.json"),
        prior_owner,
    )?;
    acquire_recovery(
        Directory::open_anchor(&path)?,
        next,
        budget(&clock)?,
        &token,
        &clock,
    )?
    .withdraw_prepared()?;
    fixture::acquire_writer(
        Directory::open_anchor(&path)?,
        scope(),
        budget(&clock)?,
        &token,
        &clock,
    )?
    .withdraw_unlaunched()?;
    Ok(())
}
struct Decoder;
impl provenant_os::capture::FrameDecoder for Decoder {
    fn decode(
        &self,
        frame: &[u8],
    ) -> std::result::Result<provenant_os::capture::FrameEvent, provenant_os::capture::DecodeFailure>
    {
        if frame == b"crash-guardian" {
            std::process::exit(70);
        }
        // `usage:KEY:TOKENS` is a fake provider's live usage report.
        if let Some(rest) = frame.strip_prefix(b"usage:") {
            let text =
                std::str::from_utf8(rest).map_err(|_| provenant_os::capture::DecodeFailure)?;
            let (key, tokens) = text
                .split_once(':')
                .ok_or(provenant_os::capture::DecodeFailure)?;
            return Ok(provenant_os::capture::FrameEvent::Usage {
                key: key
                    .parse()
                    .map_err(|_| provenant_os::capture::DecodeFailure)?,
                tokens: tokens
                    .parse()
                    .map_err(|_| provenant_os::capture::DecodeFailure)?,
                context: None,
            });
        }
        Ok(if frame == b"terminal" {
            provenant_os::capture::FrameEvent::Terminal
        } else {
            provenant_os::capture::FrameEvent::Progress
        })
    }
}
fn budget(clock: &SystemClock) -> Result<WaitBudget> {
    budget_seconds(clock, 5)
}
fn budget_seconds(clock: &SystemClock, seconds: u64) -> Result<WaitBudget> {
    use provenant_core::Clock;
    Ok(WaitBudget::cli(clock.mono_now(), seconds)?)
}
fn start(
    root: &Path,
    name: &str,
    scenario: &str,
    extra: &[OsString],
    plan: CapturePlan,
) -> Result<(CustodyLease, CustodyHandle)> {
    // Run the existing escape scenarios with the provider held before it
    // forks, until a scoped observation has actually succeeded. The escape
    // itself still happens and detaches before its parent can be observed.
    let state = root.join("PROVENANT_STATE_DIR");
    let scoped_escape = state.join("s2-live-tree").is_file()
        && matches!(
            scenario,
            "s2-detach-provider" | "s2-registered-detach-provider"
        );
    let mut args = extra.to_vec();
    let warm = if scoped_escape {
        let seen = state.join("s2-live-tree-seen");
        match std::fs::remove_file(&seen) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let socket = root.join(format!("{name}-scoped-warm.sock"));
        let listener = UnixListener::bind(&socket)?;
        args.push(socket.into_os_string());
        Some((listener, seen))
    } else {
        None
    };
    let (writer, handle, _) = start_with_custody_identity(root, name, scenario, &args, plan)?;
    if let Some((listener, seen)) = warm {
        let mut stream = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
        byte(&mut stream, b'R')?;
        wait_for_file(&seen)?;
        stream.write_all(b"S")?;
    }
    Ok((writer, handle))
}
fn start_with_custody_identity(
    root: &Path,
    name: &str,
    scenario: &str,
    extra: &[OsString],
    plan: CapturePlan,
) -> Result<(CustodyLease, CustodyHandle, provenant_os::fs::Metadata)> {
    start_with_profile(root, name, scenario, extra, plan, None)
}

fn start_with_profile(
    root: &Path,
    name: &str,
    scenario: &str,
    extra: &[OsString],
    plan: CapturePlan,
    confined: Option<(Vec<OsString>, provenant_supervisor::ProfileFile)>,
) -> Result<(CustodyLease, CustodyHandle, provenant_os::fs::Metadata)> {
    let writer = root.join(format!("{name}-writer"));
    let attempt = root.join(format!("{name}-attempt"));
    std::fs::create_dir(&writer)?;
    std::fs::create_dir(&attempt)?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let mut writer = fixture::acquire_writer(
        Directory::open_anchor(&writer)?,
        scope(),
        budget(&clock)?,
        &cancel,
        &clock,
    )?;
    let publication = PublicationReservation::prepare(
        Directory::open_anchor(&attempt)?,
        budget(&clock)?,
        &cancel,
        &clock,
    )?;
    let identity = publication.custody_metadata()?;
    let mut command = ProviderCommand {
        resource_sample_interval: None,
        publication_values: Default::default(),
        policy: Default::default(),
        profile_file: None,
        priority: 0,
        lane_ports: None,
        requester: provenant_core::ActorId::from_bytes([4; 16]),
        resolved_route: "fixture/provider".into(),
        permission_plan_digest: provenant_core::Digest::from_bytes([0; 32]),
        key: provenant_supervisor::custody::fixture_key(3),
        config_environment: fixture::config_environment(),
        argv: fixture::argv_with_args(scenario, extra)?,
        environment: fixture::environment(root),
        cwd: root.into(),
        stdin: vec![],
        secret_input: None,
        holder_context: Vec::new(),
    };
    if let Some((argv, profile)) = confined {
        command.argv = argv;
        command.profile_file = Some(profile);
    }
    let handle = launch(
        OwnedLaunch {
            command,
            lease: &mut writer,
            handshake: budget(&clock)?,
            cancel: &cancel,
            clock: &clock,
        },
        plan,
        publication,
    )?;
    Ok((writer, handle, identity))
}
fn exited(handle: &CustodyHandle) -> Result<ExitObservation> {
    let clock = SystemClock::new();
    match observe(handle, budget(&clock)?, &CancelToken::new(), &clock)? {
        Observation::Exited(exit) => Ok(*exit),
        other => Err(io::Error::other(format!("expected exit, got {other:?}")).into()),
    }
}
fn byte(stream: &mut UnixStream, expected: u8) -> Result<()> {
    assert_eq!(
        fixture::fixture_read_byte(stream, Duration::from_secs(5))?,
        expected
    );
    Ok(())
}
/// A single native process read can be transiently `Unknown` on macOS, and a
/// just-spawned process can miss the first read. Wait for an observable fact
/// rather than treating one read as proof of identity (#4125).
fn process_identity(pid: i64) -> Result<ProcessIdentity> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fixture::RecordedBootObserver.observe(pid) {
            ProcessObservation::Present(fact) => return Ok(fact.identity),
            _ if Instant::now() < deadline => {
                wait_step(deadline);
            }
            other => {
                return Err(io::Error::other(format!(
                    "process identity {pid} unavailable: {other:?}"
                ))
                .into());
            }
        }
    }
}
fn read_pid_line(stream: &mut UnixStream) -> Result<i64> {
    let mut bytes = Vec::new();
    loop {
        let byte = fixture::fixture_read_byte(stream, Duration::from_secs(5))?;
        if byte == b'\n' {
            break;
        }
        if !byte.is_ascii_digit() || bytes.len() >= 20 {
            return Err(io::Error::other("invalid fixture PID line").into());
        }
        bytes.push(byte);
    }
    let text = std::str::from_utf8(&bytes)?;
    Ok(text.parse()?)
}
fn reservation_has_descendant(path: &Path, expected: &ProcessIdentity) -> Result<bool> {
    let bytes = std::fs::read(path)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    let Some(descendants) = value
        .get("descendants")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(false);
    };
    for value in descendants {
        let identity: ProcessIdentity = serde_json::from_value(value.clone())?;
        if identity == *expected {
            return Ok(true);
        }
    }
    Ok(false)
}
// Ten real-time census cadences exceeded nextest's 30-second terminate-after,
// killing the test before its assertion could report. Bound the diagnostic wait
// below that limit so a regression fails here with a message. A census is
// entry-bounded, so this deadline is not a guarantee of completion.
fn wait_for_census_record(path: &Path, incomplete: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let last = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(value) => {
                    if value.get("census_incomplete").and_then(|v| v.as_bool()) == Some(incomplete)
                    {
                        return Ok(());
                    }
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                Err(_) => format!("unparsable: {}", String::from_utf8_lossy(&bytes)),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => "absent".to_owned(),
            Err(error) => format!("unreadable: {error}"),
        };
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "reservation census_incomplete did not become {incomplete}; last reservation: {last}"
            )).into());
        }
        wait_step(deadline);
    }
}
fn wait_for_descendant(path: &Path, identity: &ProcessIdentity) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if reservation_has_descendant(path, identity)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("provider descendant was not durably tracked").into());
        }
        wait_step(deadline);
    }
}
fn wait_for_registry_reads(home: &Path, minimum: u64) -> Result<()> {
    let path = home.join("s2-registry-reads");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let reads = std::fs::read_to_string(&path)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        if reads >= minimum {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("guardian did not revisit nested registration").into());
        }
        wait_step(deadline);
    }
}
fn wait_for_file(path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if path.is_file() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("fixture marker was not published").into());
        }
        wait_step(deadline);
    }
}
fn wait_for_identity_absence(identity: &ProcessIdentity) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fixture::RecordedBootObserver.observe(identity.pid) {
            ProcessObservation::Absent => return Ok(()),
            ProcessObservation::Present(fact) if fact.identity != *identity => return Ok(()),
            ProcessObservation::Present(_) | ProcessObservation::Unknown(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("fixture descendant did not exit").into());
        }
        wait_step(deadline);
    }
}
fn immediate_exit_identity_survives_absent_observation(root: &Path) -> Result<()> {
    std::fs::create_dir(root.join("PROVENANT_STATE_DIR"))?;
    std::fs::write(
        root.join("PROVENANT_STATE_DIR/s2-provider-exit-first"),
        b"gate",
    )?;
    let (_writer, handle) = start(root, "immediate", "bytes", &[], CapturePlan::default())?;
    let exit = exited(&handle)?;
    let reservation = std::fs::read_to_string(
        root.join("immediate-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json"),
    )?;
    assert!(
        !exit.unresolved_cleanup,
        "exit={exit:?}, reservation={reservation}"
    );
    let record: serde_json::Value = serde_json::from_str(&reservation)?;
    assert!(record["provider"].is_object(), "{reservation}");
    assert!(
        root.join("PROVENANT_STATE_DIR/s2-provider-observed-absent")
            .exists()
    );
    Ok(())
}
fn cleanup_retries_a_transient_census_failure(root: &Path) -> Result<()> {
    std::fs::create_dir(root.join("PROVENANT_STATE_DIR"))?;
    std::fs::write(
        root.join("PROVENANT_STATE_DIR/s2-census-errors-left"),
        b"30",
    )?;
    let (_writer, handle) = start(root, "transient", "bytes", &[], CapturePlan::default())?;
    let exit = exited(&handle)?;
    assert!(!exit.unresolved_cleanup, "{exit:?}");
    assert_eq!(
        exit.warnings
            .iter()
            .filter(|warning| *warning == "cleanup census unavailable; retrying")
            .count(),
        1,
        "{exit:?}"
    );
    assert_eq!(exit.omitted_warnings, 0);
    Ok(())
}
fn live_census_failure_warns_once(root: &Path) -> Result<()> {
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    let counter = state.join("s2-census-errors-left");
    std::fs::write(&counter, b"3")?;
    let socket = root.join("live-census.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "live-census",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read(&counter).map_or(true, |value| value != b"0") {
        if Instant::now() >= deadline {
            return Err(io::Error::other("live census failures were not observed").into());
        }
        wait_step(deadline);
    }
    drop(held);
    let exit = exited(&handle)?;
    assert_eq!(
        exit.warnings
            .iter()
            .filter(|warning| *warning == "live process census incomplete")
            .count(),
        1,
        "{exit:?}"
    );
    Ok(())
}
fn unchanged_census_does_not_publish_tracking(root: &Path) -> Result<()> {
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    // Failed process watches make the guardian take repeated full censuses.
    std::fs::write(state.join("s2-fail-process-watch"), b"fail")?;
    let trace = state.join("s2-idle-census-trace");
    std::fs::write(&trace, b"")?;
    let socket = root.join("tracking.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "tracking",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let count_full_censuses = |trace: &[u8]| trace.iter().filter(|kind| **kind == b'F').count();
    let baseline = provenant_test_support::wait_for(
        "initial full census",
        Duration::from_secs(5),
        || std::fs::read(&trace).map(|trace| count_full_censuses(&trace)),
        |observed| observed.as_ref().is_ok_and(|count| *count > 0),
    )
    .map_err(io::Error::other)?
    .map_err(io::Error::other)?;
    let reservation = root
        .join("tracking-writer")
        .join(scope().attempt.to_string())
        .join("reservation.json");
    // The first censuses may still publish a changing process tree (the trace
    // line precedes its publication); take the baseline once two more have run.
    let settled = provenant_test_support::wait_for(
        "tracking settled",
        Duration::from_secs(5),
        || std::fs::read(&trace).map(|trace| count_full_censuses(&trace)),
        |observed| observed.as_ref().is_ok_and(|count| *count > baseline + 2),
    )
    .map_err(io::Error::other)?
    .map_err(io::Error::other)?;
    let before = std::fs::read(&reservation)?;
    let _observed = provenant_test_support::wait_for(
        "next full census",
        Duration::from_secs(5),
        || std::fs::read(&trace).map(|trace| count_full_censuses(&trace)),
        |observed| observed.as_ref().is_ok_and(|count| *count > settled + 1),
    )
    .map_err(io::Error::other)?;
    assert_eq!(std::fs::read(&reservation)?, before);
    stop(&handle, StopReason::ExplicitCancellation)?;
    assert_eq!(
        exited(&handle)?.stop_reason,
        Some(StopReason::ExplicitCancellation)
    );
    drop(held);
    Ok(())
}

fn idle_supervisor(root: &Path) -> Result<()> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(S2_PRODUCTION_SHAPE), b"no registry")?;
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    std::fs::write(state.join("s2-live-tree"), b"enabled")?;
    std::fs::write(state.join("s2-constant-cpu"), b"enabled")?;
    let socket = root.join("idle-census.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "idle-census",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    // The first walk installs filters and the confirmation walk closes that
    // registration gap. No process forks or exits after this point.
    wait_for_file(&state.join("s2-live-tree-seen"))?;
    let attempt = root.join("idle-census-attempt");
    capture_idle_cpu(&attempt)?;
    assert!(
        !home.join("graph-children-read").exists(),
        "live census and cleanup must not read host graph checkpoints"
    );
    // A valid atomic cancel still wakes and stops the sleeping driver.
    stop(&handle, StopReason::ExplicitCancellation)?;
    let exit = exited(&handle)?;
    drop(held);
    assert_eq!(exit.stop_reason, Some(StopReason::ExplicitCancellation));
    Ok(())
}

fn capture_idle_cpu(attempt: &Path) -> Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        fixture::capture_guardian_cpu(attempt)?
    )?;
    Ok(())
}

fn process_watch_failure_records_one_fallback(root: &Path) -> Result<()> {
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    std::fs::write(state.join("s2-fail-process-watch"), b"fail")?;
    std::fs::write(state.join("s2-live-tree"), b"enabled")?;
    let socket = root.join("watch-failure.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "watch-failure",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    wait_for_file(&state.join("s2-process-watch-failed"))?;
    drop(held);
    let exit = exited(&handle)?;
    assert_eq!(
        exit.warnings
            .iter()
            .filter(|warning| *warning
                == "process events or scoped census unavailable; using full scan")
            .count(),
        1,
        "{exit:?}"
    );
    Ok(())
}
fn descendant_journal_failure_is_reported(root: &Path) -> Result<()> {
    std::fs::create_dir(root.join("PROVENANT_STATE_DIR"))?;
    std::fs::write(
        root.join("PROVENANT_STATE_DIR/s2-tracking-failure"),
        b"fail",
    )?;
    let socket = root.join("tracking.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "tracking",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read(root.join("PROVENANT_STATE_DIR/s2-tracking-failures"))
        .map_or(true, |bytes| bytes.len() < 4)
    {
        assert!(
            Instant::now() < deadline,
            "journal failures were not retried"
        );
        wait_step(deadline);
    }
    std::fs::remove_dir(
        root.join("tracking-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json"),
    )?;
    std::fs::rename(
        root.join("tracking-writer/reservation.saved"),
        root.join("tracking-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json"),
    )?;
    let reservation = root
        .join("tracking-writer")
        .join(scope().attempt.to_string())
        .join("reservation.json");
    wait_for_census_record(&reservation, true)?;
    drop(held);
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, None);
    assert_eq!(
        exit.warnings
            .iter()
            .filter(|warning| *warning == "descendant journal publication failed")
            .count(),
        1,
        "{exit:?}"
    );
    Ok(())
}
fn live_provider_publishes_initial_checkpoint(root: &Path) -> Result<()> {
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    std::fs::write(state.join("s2-census-skip-gate-once"), b"skip first census")?;
    std::fs::write(state.join(S2_CENSUS_GATE_ONCE), b"hold second live census")?;
    let socket = root.join("initial.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "initial",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    wait_for_file(&state.join(S2_CENSUS_PAUSED))?;
    // Allow one loop turn even if spawning took more than the census interval.
    // Pause the second census before the periodic checkpoint; Run must already
    // have an initial observation of the healthy provider.
    let checkpoint = std::fs::read(root.join("initial-attempt/process.json"));
    std::fs::write(state.join(S2_CENSUS_RELEASE), b"resume")?;
    drop(held);
    let exit = exited(&handle)?;
    let checkpoint: serde_json::Value = serde_json::from_slice(&checkpoint?)?;
    assert!(checkpoint["provider"].is_object());
    assert_eq!(checkpoint["phase"], "running");
    assert_eq!(exit.stop_reason, None);
    Ok(())
}
fn held_custody_is_released_only_after_guardian_exit(root: &Path) -> Result<()> {
    // Spec: docs/specs/run-launch.md#admission-and-custody
    let name = "custody";
    let socket = root.join("custody.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle, identity) = start_with_custody_identity(
        root,
        name,
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut provider = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut provider, b'R')?;
    assert!(!handle.custody_released(&identity));
    let evidence = Directory::open_anchor(&root.join(format!("{name}-writer")))?;
    let evidence = attempt_evidence(&evidence, scope())?;
    assert!(matches!(
        evidence.try_lock_existing(
            OsStr::new("guardian.lock"),
            provenant_os::fs::LockMode::Exclusive
        ),
        Err(provenant_os::fs::FsError::LockTimeout { .. })
    ));
    let guardian = reservation_identity(&root.join(format!("{name}-writer")), "guardian")?;
    stop(&handle, StopReason::ExplicitCancellation)?;
    exited(&handle)?;
    fixture::guardian_exit_status(u32::try_from(guardian.pid)?, Duration::from_secs(5))?;
    assert!(handle.custody_released(&identity));
    assert!(
        evidence
            .try_lock_existing(
                OsStr::new("guardian.lock"),
                provenant_os::fs::LockMode::Exclusive
            )
            .is_ok()
    );
    Ok(())
}
fn normal_exit_and_terminal_beyond_capture_cap(root: &Path) -> Result<()> {
    let (_writer, handle) = start(
        root,
        "normal",
        "bytes",
        &[],
        CapturePlan {
            stdout: StreamMode::Capture { limit: 3 },
            ..CapturePlan::default()
        },
    )?;
    let exit = exited(&handle)?;
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    assert!(exit.terminal_observed);
    assert!(
        !exit.unresolved_cleanup,
        "{exit:?}; reservation={:?}",
        std::fs::read_to_string(
            root.join("normal-writer")
                .join(scope().attempt.to_string())
                .join("reservation.json")
        )
    );
    #[cfg(target_os = "macos")]
    {
        let record: serde_json::Value = serde_json::from_slice(&std::fs::read(
            root.join("normal-attempt/process-exit.json"),
        )?)?;
        assert_eq!(
            record["settlement_evidence"],
            "darwin_census_and_custody_lease"
        );
    }
    assert_eq!(exit.stdout.bytes, 14);
    assert_eq!(
        std::fs::read(root.join("normal-attempt/stdout.log"))?,
        b"a\0b"
    );
    assert!(
        root.join("normal-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json")
            .is_file()
    );
    Ok(())
}
fn cancelled_reader_preserves_healthy_custody_and_cancel_escalates(root: &Path) -> Result<()> {
    let socket = root.join("cancel.sock");
    let listener = UnixListener::bind(&socket)?;
    let (writer, handle) = start(
        root,
        "cancel",
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        observe(&handle, budget(&clock)?, &cancel, &clock),
        Err(CustodyError::Cancelled)
    ));
    assert!(!root.join("cancel-attempt/process-exit.json").exists());
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::Requested
    );
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::AlreadyRequested
    );
    let exit = exited(&handle)?;
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Signal(9))
    );
    assert_eq!(exit.stop_reason, Some(StopReason::ExplicitCancellation));
    drop(writer);
    assert!(
        root.join("cancel-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json")
            .is_file()
    );
    Ok(())
}
// The guardian re-execs this harness with `internal supervise`, so this real
// handoff belongs in the harness-false integration fixture, not a libtest
// unit-test process.
fn guardian_publishes_typed_steered_stop_and_delivery_ordering(root: &Path) -> Result<()> {
    let socket = root.join("steered-stop.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "steered-stop",
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut provider = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut provider, b'R')?;
    assert_eq!(stop(&handle, StopReason::Steered)?, StopReceipt::Requested);
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, Some(StopReason::Steered));
    assert_eq!(exit.cancel_delivered_before_exit, Some(true));
    assert!(exit.delivered_signals.contains(&libc::SIGTERM.into()));
    Ok(())
}
fn held_stop_ignores_lane_written_summary_and_cancel_request(root: &Path) -> Result<()> {
    let socket = root.join("held.sock");
    let listener = UnixListener::bind(&socket)?;
    let (writer, _handle) = start(
        root,
        "held",
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    // A lane that can write the attempt directory deletes the launch summary
    // and plants a stop for another requester, which the guardian ignores.
    let attempt = root.join("held-attempt");
    std::fs::remove_file(attempt.join("launch.json"))?;
    let scope = scope();
    let planted = serde_json::json!({
        "schema_version": 1,
        "scope": scope,
        "request_id": format!("{}.{}.stop", scope.attempt, scope.generation),
        "requester": provenant_core::ActorId::from_bytes([66; 16]),
        "reason": "explicit_cancellation",
    });
    std::fs::write(
        attempt.join("stop-intent.json"),
        serde_json::to_vec(&planted)?,
    )?;
    let handle = hold(
        Directory::open_anchor(&attempt)?,
        scope,
        provenant_core::ActorId::from_bytes([4; 16]),
    );
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::Requested
    );
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, Some(StopReason::ExplicitCancellation));
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::AlreadyRequested
    );
    drop(writer);
    Ok(())
}
fn cancel_request(scope: Scope, requester: provenant_core::ActorId) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "scope": scope,
        "request_id": format!("{}.{}.stop", scope.attempt, scope.generation),
        "requester": requester,
        "reason": "explicit_cancellation",
    })
}
// The test cannot reach the supervisor's private mkfifo binding.
#[allow(clippy::disallowed_methods)]
fn mkfifo(path: &Path) -> Result<()> {
    if !std::process::Command::new("/usr/bin/mkfifo")
        .arg(path)
        .status()?
        .success()
    {
        return Err("mkfifo failed".into());
    }
    Ok(())
}
fn held_stop_replaces_what_a_lane_left_but_reattach_keeps_a_later_generation(
    root: &Path,
) -> Result<()> {
    let requester = provenant_core::ActorId::from_bytes([4; 16]);
    let later = Scope {
        generation: 2,
        ..scope()
    };
    let outside = root.join("outside");
    std::fs::write(&outside, b"untouched")?;
    type Plant<'a> = &'a dyn Fn(&Path) -> Result<()>;
    let plants: [(&str, Plant<'_>); 5] = [
        ("garbage", &|path| {
            Ok(std::fs::write(path, b"not a request")?)
        }),
        ("later", &|path| {
            Ok(std::fs::write(
                path,
                serde_json::to_vec(&cancel_request(later, requester))?,
            )?)
        }),
        ("symlink", &|path| {
            Ok(std::os::unix::fs::symlink(&outside, path)?)
        }),
        ("fifo", &mkfifo),
        ("oversize", &|path| {
            Ok(std::fs::write(path, vec![b' '; 2 << 20])?)
        }),
    ];
    // A held handle replaces whatever a lane left, since the guardian would
    // ignore it, and the replacement is a regular file naming its requester.
    for (name, plant) in plants {
        let attempt = root.join(format!("{name}-attempt"));
        std::fs::create_dir(&attempt)?;
        plant(&attempt.join("stop-intent.json"))?;
        let handle = hold(Directory::open_anchor(&attempt)?, scope(), requester);
        assert_eq!(
            stop(&handle, StopReason::ExplicitCancellation)?,
            StopReceipt::Requested,
            "{name}"
        );
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(attempt.join("stop-intent.json"))?)?;
        assert_eq!(written, cancel_request(scope(), requester), "{name}");
    }
    assert_eq!(std::fs::read(&outside)?, b"untouched");
    // A directory refuses the rename, so it stays an accepted limit.
    let blocked = root.join("directory-attempt");
    std::fs::create_dir_all(blocked.join("stop-intent.json"))?;
    assert!(
        stop(
            &hold(Directory::open_anchor(&blocked)?, scope(), requester),
            StopReason::ExplicitCancellation
        )
        .is_err()
    );
    // A reattached handle may be stale, so it never displaces a later
    // generation's request.
    let attempt = root.join("reattach-attempt");
    std::fs::create_dir(&attempt)?;
    let summary =
        serde_json::json!({"schema_version": 1, "scope": scope(), "requester": requester});
    std::fs::write(attempt.join("launch.json"), serde_json::to_vec(&summary)?)?;
    std::fs::write(
        attempt.join("stop-intent.json"),
        serde_json::to_vec(&cancel_request(later, requester))?,
    )?;
    let handle = reattach(Directory::open_anchor(&attempt)?, scope())?;
    assert!(matches!(
        stop(&handle, StopReason::ExplicitCancellation),
        Err(CustodyError::InvalidRecord)
    ));
    let kept: serde_json::Value =
        serde_json::from_slice(&std::fs::read(attempt.join("stop-intent.json"))?)?;
    assert_eq!(kept, cancel_request(later, requester));
    Ok(())
}
fn publication_failure_retains_the_lease_and_retries_without_overwrite(root: &Path) -> Result<()> {
    let socket = root.join("pending.sock");
    let listener = UnixListener::bind(&socket)?;
    let (writer, handle) = start(
        root,
        "pending",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let destination = root.join("pending-attempt/process-exit.json");
    std::fs::create_dir(&destination)?;
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let observation = std::fs::read(root.join("pending-attempt/process.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        if observation
            .as_ref()
            .and_then(|v| v.get("publication_pending"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("publication pending was not observable").into());
        }
        wait_step(deadline);
    }
    drop(writer);
    let clock = SystemClock::new();
    assert!(
        Directory::open_anchor(&root.join("pending-writer"))?
            .lock(
                OsStr::new("writer.lock"),
                provenant_os::fs::LockMode::Exclusive,
                WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
                &CancelToken::new(),
                &clock
            )
            .is_err()
    );
    std::fs::remove_dir(&destination)?;
    let exit = exited(&handle)?;
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    assert_eq!(exit.stop_reason, None);
    let bytes = std::fs::read(&destination)?;
    let directory = Directory::open_anchor(&root.join("pending-attempt"))?;
    assert!(
        directory
            .atomic_write(
                OsStr::new("process-exit.json"),
                ".late-",
                b"{}",
                provenant_os::fs::PublishMode::NoReplace
            )
            .is_err()
    );
    assert_eq!(std::fs::read(destination)?, bytes);
    Ok(())
}
fn never_spawned_cancel_is_published(root: &Path) -> Result<()> {
    let writer_path = root.join("prelaunch-writer");
    let attempt_path = root.join("prelaunch-attempt");
    std::fs::create_dir(&writer_path)?;
    std::fs::create_dir(&attempt_path)?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let mut writer = fixture::acquire_writer(
        Directory::open_anchor(&writer_path)?,
        scope(),
        budget(&clock)?,
        &cancel,
        &clock,
    )?;
    let publication = PublicationReservation::prepare(
        Directory::open_anchor(&attempt_path)?,
        budget(&clock)?,
        &cancel,
        &clock,
    )?;
    let command = ProviderCommand {
        resource_sample_interval: None,
        publication_values: Default::default(),
        policy: Default::default(),
        profile_file: None,
        priority: 0,
        lane_ports: None,
        requester: provenant_core::ActorId::from_bytes([4; 16]),
        resolved_route: "fixture/provider".into(),
        permission_plan_digest: provenant_core::Digest::from_bytes([0; 32]),
        key: provenant_supervisor::custody::fixture_key(3),
        config_environment: fixture::config_environment(),
        argv: fixture::argv("exit")?,
        environment: fixture::environment(root),
        cwd: root.into(),
        stdin: vec![],
        secret_input: None,
        holder_context: Vec::new(),
    };
    cancel.cancel();
    let failure = launch(
        OwnedLaunch {
            command,
            lease: &mut writer,
            handshake: budget(&clock)?,
            cancel: &cancel,
            clock: &clock,
        },
        CapturePlan::default(),
        publication,
    )
    .err()
    .ok_or_else(|| io::Error::other("cancelled launch unexpectedly succeeded"))?;
    assert!(matches!(failure.error.as_ref(), CustodyError::Cancelled));
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(attempt_path.join("process-exit.json"))?)?;
    assert_eq!(record["never_spawned"], true);
    assert!(!attempt_path.join("launch.json").exists());
    Ok(())
}
fn terminal_frame_closes_provider_stdin(root: &Path) -> Result<()> {
    let writer_path = root.join("stdin-writer");
    let attempt_path = root.join("stdin-attempt");
    std::fs::create_dir(&writer_path)?;
    std::fs::create_dir(&attempt_path)?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let mut writer = fixture::acquire_writer(
        Directory::open_anchor(&writer_path)?,
        scope(),
        budget(&clock)?,
        &cancel,
        &clock,
    )?;
    let publication = PublicationReservation::prepare(
        Directory::open_anchor(&attempt_path)?,
        budget(&clock)?,
        &cancel,
        &clock,
    )?;
    let command = ProviderCommand {
        resource_sample_interval: None,
        publication_values: Default::default(),
        policy: Default::default(),
        profile_file: None,
        priority: 0,
        lane_ports: None,
        requester: provenant_core::ActorId::from_bytes([4; 16]),
        resolved_route: "fixture/provider".into(),
        permission_plan_digest: provenant_core::Digest::from_bytes([0; 32]),
        key: provenant_supervisor::custody::fixture_key(3),
        config_environment: fixture::config_environment(),
        argv: fixture::argv("terminal-stdin")?,
        environment: fixture::environment(root),
        cwd: root.into(),
        stdin: vec![b'p'; 256 * 1024],
        secret_input: None,
        holder_context: Vec::new(),
    };
    let handle = launch(
        OwnedLaunch {
            command,
            lease: &mut writer,
            handshake: budget(&clock)?,
            cancel: &cancel,
            clock: &clock,
        },
        CapturePlan::default(),
        publication,
    )?;
    let exit = exited(&handle)?;
    assert!(exit.terminal_observed);
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    assert_eq!(
        std::fs::read(attempt_path.join("stdout.log"))?,
        b"terminal\nEOF\n"
    );
    Ok(())
}
fn owner_process(root: &Path) -> Result<()> {
    let (writer, _handle) = start(
        root,
        "orphan",
        "wait-on-socket",
        &[root.join("orphan.sock").into_os_string()],
        CapturePlan::default(),
    )?;
    let mut peer = UnixStream::connect(root.join("owner-ready.sock"))?;
    use std::io::{Read, Write};
    peer.write_all(b"R")?;
    let mut bytes = [0];
    let _ = peer.read(&mut bytes)?;
    drop(writer);
    Ok(())
}
fn owner_with_descendant(root: &Path) -> Result<()> {
    // This caller is detached without the separate fixture-owner cancellation
    // hook: the guardian must follow its ordinary production cleanup path.
    assert!(std::env::var_os(provenant_supervisor::FIXTURE_OWNER_PID_ENV).is_none());
    let (writer, _handle) = start(
        root,
        "orphan-tree",
        "s2-setsid-provider",
        &[
            root.join("orphan-descendant.sock").into_os_string(),
            root.join("orphan-provider.sock").into_os_string(),
        ],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut peer = UnixStream::connect(root.join("owner-ready.sock"))?;
    peer.write_all(b"R")?;
    let mut bytes = [0];
    let _ = peer.read(&mut bytes)?;
    drop(writer);
    Ok(())
}
fn setsid_descendant_is_tracked_before_exit_and_reaped_after_it(root: &Path) -> Result<()> {
    let ready_path = root.join("setsid-ready.sock");
    let gate_path = root.join("setsid-gate.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let gate_listener = UnixListener::bind(&gate_path)?;
    let (_writer, handle) = start(
        root,
        "setsid",
        "s2-setsid-provider",
        &[ready_path.into_os_string(), gate_path.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut descendant_stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut descendant_stream, b'R')?;
    let pid = read_pid_line(&mut descendant_stream)?;
    let descendant = process_identity(pid)?;
    assert_eq!(descendant.session_id, pid);
    assert_eq!(descendant.group_id, pid);
    let mut gate = fixture::fixture_accept(&gate_listener, Duration::from_secs(5))?;
    byte(&mut gate, b'R')?;
    wait_for_descendant(
        &root
            .join("setsid-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json"),
        &descendant,
    )?;
    drop(gate);
    let exit = exited(&handle)?;
    // The lane's recorded tree ends with the provider (#3545).
    #[cfg(target_os = "macos")]
    {
        assert!(!exit.unresolved_cleanup, "{exit:?}");
        wait_for_identity_absence(&descendant)?;
    }
    #[cfg(not(target_os = "macos"))]
    assert!(
        exit.unresolved_cleanup,
        "a live setsid descendant still holds custody"
    );
    drop(descendant_stream);
    wait_for_identity_absence(&descendant)?;
    Ok(())
}
fn descendant_stays_attributed_after_parent_exit_and_session_change(root: &Path) -> Result<()> {
    descendant_session_after_parent(root, false)
}

fn descendant_of_100ms_parent_stays_attributed(root: &Path) -> Result<()> {
    descendant_session_after_parent(root, true)
}

fn descendant_session_after_parent(root: &Path, timed: bool) -> Result<()> {
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    std::fs::write(state.join("s2-live-tree"), b"enabled")?;
    let descendant_listener = UnixListener::bind(root.join("short-descendant.sock"))?;
    let parent_listener = UnixListener::bind(root.join("short-parent.sock"))?;
    let provider_listener = UnixListener::bind(root.join("short-provider.sock"))?;
    let warm_listener = if timed {
        Some(UnixListener::bind(root.join("short-warm.sock"))?)
    } else {
        None
    };
    let mut paths = vec![
        root.join("short-descendant.sock").into_os_string(),
        root.join("short-parent.sock").into_os_string(),
        root.join("short-provider.sock").into_os_string(),
    ];
    if timed {
        paths.push(root.join("short-warm.sock").into_os_string());
    }
    let (_writer, handle) = start(
        root,
        "short",
        "s2-short-parent-provider",
        &paths,
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    if let Some(listener) = warm_listener {
        let mut warm = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
        byte(&mut warm, b'R')?;
        wait_for_file(&state.join("s2-live-tree-seen"))?;
        warm.write_all(b"S")?;
    }
    let mut descendant_stream =
        fixture::fixture_accept(&descendant_listener, Duration::from_secs(5))?;
    byte(&mut descendant_stream, b'R')?;
    let descendant = process_identity(read_pid_line(&mut descendant_stream)?)?;
    let mut parent_stream = fixture::fixture_accept(&parent_listener, Duration::from_secs(5))?;
    byte(&mut parent_stream, b'R')?;
    let parent = process_identity(read_pid_line(&mut parent_stream)?)?;
    let parent_deadline = Instant::now() + Duration::from_millis(100);
    let mut provider_stream = fixture::fixture_accept(&provider_listener, Duration::from_secs(5))?;
    byte(&mut provider_stream, b'R')?;
    let reservation = root
        .join("short-writer")
        .join(scope().attempt.to_string())
        .join("reservation.json");
    if timed {
        while Instant::now() < parent_deadline {
            wait_step(parent_deadline);
        }
    } else {
        wait_for_descendant(&reservation, &parent)?;
        wait_for_descendant(&reservation, &descendant)?;
        wait_for_file(&state.join("s2-live-tree-seen"))?;
    }
    drop(parent_stream);
    wait_for_zombie(&parent)?;
    descendant_stream.write_all(b"S")?;
    byte(&mut descendant_stream, b'S')?;
    let escaped = process_identity(descendant.pid)?;
    assert_eq!(escaped, descendant);
    assert_eq!(escaped.session_id, descendant.pid);
    assert_eq!(escaped.group_id, descendant.pid);
    drop(provider_stream);
    let exit = exited(&handle)?;
    // Retained ancestry proof lets cleanup end it after the provider exits.
    #[cfg(target_os = "macos")]
    {
        assert!(!exit.unresolved_cleanup, "{exit:?}");
        wait_for_identity_absence(&descendant)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(exit.unresolved_cleanup, "{exit:?}");
        assert!(exit.unresolved_pids.contains(&descendant.pid), "{exit:?}");
    }
    drop(descendant_stream);
    wait_for_identity_absence(&descendant)?;
    Ok(())
}
/// A lane with a nested Provenant child registers a nested owner whose custody macOS cannot
/// prove; that must not stop cleanup ending a different, exact escapee, and
/// cleanup must not repeat a signal to a provider that is already gone.
#[cfg(target_os = "macos")]
fn escapee_is_ended_beside_an_unprovable_nested_owner_without_repeated_failures(
    root: &Path,
) -> Result<()> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    let ready_path = root.join("esc-ready.sock");
    let owner_path = root.join("esc-owner.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let owner_listener = UnixListener::bind(&owner_path)?;
    let (_writer, handle) = start(
        root,
        "esc",
        "s2-registered-detach-provider",
        &[
            ready_path.into_os_string(),
            scope().attempt.sandbox_lookup_name().into(),
            owner_path.into_os_string(),
        ],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut stream, b'R')?;
    let escapee = process_identity(read_pid_line(&mut stream)?)?;
    let mut owner = fixture::fixture_accept(&owner_listener, Duration::from_secs(5))?;
    byte(&mut owner, b'R')?;
    let owner_identity: ProcessIdentity =
        serde_json::from_slice(&std::fs::read(home.join("s2-owner.json"))?)?;
    let exit = exited(&handle)?;
    // The owner is protected and still holds custody, so the exit is unresolved
    // for the whole cleanup budget; the escapee is nevertheless gone.
    assert!(exit.unresolved_cleanup, "{exit:?}");
    wait_for_identity_absence(&escapee)?;
    assert!(!exit.unresolved_pids.contains(&escapee.pid), "{exit:?}");
    process_identity(owner_identity.pid)?;
    // Every failed provider signal also warns, so none means none repeated.
    assert!(
        !exit
            .warnings
            .iter()
            .any(|warning| warning.contains("signal failed")),
        "{exit:?}"
    );
    assert_eq!(exit.omitted_warnings, 0, "{exit:?}");
    drop(owner);
    wait_for_identity_absence(&owner_identity)?;
    Ok(())
}
/// The production custody seam: a holder with no child registry. It never
/// reports graph state, because a live graph child is a separate attempt and
/// cannot be one of this lane's cleanup candidates (#3568).
struct ProductionHolder;
impl provenant_supervisor::Holder for ProductionHolder {
    fn admit(&self, _: &[u8], _: &Directory) -> std::result::Result<(), CustodyError> {
        Ok(())
    }
    fn terminal(
        &self,
        context: &[u8],
        attempt: &Directory,
        exit: &ExitObservation,
        recovery: &Recovery,
    ) -> std::result::Result<(), CustodyError> {
        RefusingHolder { clock: false }.terminal(context, attempt, exit, recovery)
    }
}
/// A host holder whose admission always fails, as the refusal its marker names.
struct RefusingHolder {
    clock: bool,
}
impl provenant_supervisor::Holder for RefusingHolder {
    fn admit(
        &self,
        _context: &[u8],
        _attempt: &Directory,
    ) -> std::result::Result<(), CustodyError> {
        Err(if self.clock {
            CustodyError::Admission(AdmissionError::Clock)
        } else {
            CustodyError::Io(io::Error::other("/private/state/admission.sqlite3"))
        })
    }
    fn terminal(
        &self,
        _context: &[u8],
        attempt: &Directory,
        exit: &ExitObservation,
        _custody: &Recovery,
    ) -> std::result::Result<(), CustodyError> {
        // Settle at once, so the guardian does not retry release for long.
        attempt.mkdir(OsStr::new("quarantine"), 0o700)?;
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "scope": exit.scope,
            "kind": "quarantine_manifest",
        }))
        .map_err(|_| CustodyError::InvalidRecord)?;
        attempt
            .open_verified_directory(OsStr::new("quarantine"))?
            .atomic_write(
                OsStr::new("manifest.json"),
                ".test-",
                &manifest,
                provenant_os::fs::PublishMode::NoReplace,
            )?
            .require_durable()?;
        publish_release(attempt, exit.scope)
    }
}
/// The guardian publishes the reason for a refused admission: an unreadable
/// host clock is named, and any other error leaves only the generic reason,
/// with none of its text.
#[cfg(target_os = "macos")]
fn the_guardian_names_an_unreadable_host_clock_in_its_admission_refusal(root: &Path) -> Result<()> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    for (marker, name, reason) in [
        (
            "clock",
            "unreadable-clock",
            "startup spacing cannot be judged: the host monotonic clock or boot identity cannot be read",
        ),
        ("io", "other-error", "admission refused"),
    ] {
        std::fs::write(home.join(S2_REFUSE_ADMISSION), marker)?;
        let (_writer, handle) = start(root, name, "exit", &[], CapturePlan::default())?;
        let exit = exited(&handle)?;
        assert!(exit.never_spawned, "{exit:?}");
        assert_eq!(exit.warnings, vec![reason.to_owned()], "{exit:?}");
    }
    Ok(())
}
/// With no native child registry, a present host holder permits the lane's
/// own descendant and escapee stops (#3568). Graph children are separate
/// attempts, so nothing about them gates this: the escapee is ended at
/// settlement, cleanup resolves and custody is released.
#[cfg(target_os = "macos")]
fn escapee_is_ended_with_no_child_registry_and_a_present_holder(root: &Path) -> Result<()> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(S2_PRODUCTION_SHAPE), b"no registry")?;
    let case = |name: &str| -> Result<(ExitObservation, ProcessIdentity, UnixStream)> {
        let ready_path = root.join(format!("{name}.sock"));
        let ready_listener = UnixListener::bind(&ready_path)?;
        let (_writer, handle) = start(
            root,
            name,
            "s2-detach-provider",
            &[
                ready_path.into_os_string(),
                scope().attempt.sandbox_lookup_name().into(),
            ],
            CapturePlan {
                root_flush_ms: 30,
                descendant_grace_ms: 10,
                ..CapturePlan::default()
            },
        )?;
        let mut stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
        byte(&mut stream, b'R')?;
        let escapee = process_identity(read_pid_line(&mut stream)?)?;
        let exit = exited(&handle)?;
        Ok((exit, escapee, stream))
    };
    let (exit, escapee, stream) = case("empty")?;
    assert!(!exit.unresolved_cleanup, "{exit:?}");
    assert!(exit.unresolved_pids.is_empty(), "{exit:?}");
    wait_for_identity_absence(&escapee)?;
    drop(stream);
    Ok(())
}
/// Half the five-second observation backstop retained custody keeps while
/// its writer release is outstanding. The last blocker's exit must reach the
/// guardian by its exit event — or, when the exit beat watch registration,
/// by the registration round's missed-event report forcing a prompt look —
/// never by a backstop wake, which alone could take the full five seconds.
#[cfg(target_os = "macos")]
const RELEASE_AFTER_LAST_BLOCKER: Duration = Duration::from_millis(2_500);
/// Start a lane whose sandbox escapee outlives cleanup and may not be stopped,
/// so its guardian retains custody. Returns the escapee's socket, which ends
/// it when dropped, and its identity, once the unresolved exit is published.
#[cfg(target_os = "macos")]
fn retain_unstoppable_escapee(
    root: &Path,
    name: &str,
    plan: CapturePlan,
) -> Result<(UnixStream, ProcessIdentity)> {
    let (stream, escapee, handle) = launch_unstoppable_escapee(
        root,
        name,
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..plan
        },
    )?;
    let exit = exited(&handle)?;
    assert!(exit.unresolved_cleanup, "{exit:?}");
    assert_eq!(exit.unresolved_pids, vec![escapee.pid], "{exit:?}");
    Ok((stream, escapee))
}
/// Start that lane with `plan` as given and return once the escapee reports,
/// before the guardian's cleanup has published an exit.
#[cfg(target_os = "macos")]
fn launch_unstoppable_escapee(
    root: &Path,
    name: &str,
    plan: CapturePlan,
) -> Result<(UnixStream, ProcessIdentity, CustodyHandle)> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(S2_PRODUCTION_SHAPE), b"no registry")?;
    // An unreadable child registry forbids the escapee stop: only its own exit
    // settles. Graph children are separate attempts and no longer gate it.
    std::fs::write(home.join(S2_UNREADABLE_CHILD_REGISTRY), b"unavailable")?;
    let ready_path = root.join(format!("{name}.sock"));
    let ready_listener = UnixListener::bind(&ready_path)?;
    let (writer, handle) = start(
        root,
        name,
        "s2-detach-provider",
        &[
            ready_path.into_os_string(),
            scope().attempt.sandbox_lookup_name().into(),
        ],
        plan,
    )?;
    drop(writer);
    let mut stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut stream, b'R')?;
    let escapee = process_identity(read_pid_line(&mut stream)?)?;
    Ok((stream, escapee, handle))
}
/// The retention record the guardian last published on the unresolved exit.
#[cfg(target_os = "macos")]
fn published_retention(root: &Path, name: &str) -> Result<serde_json::Value> {
    let exit: serde_json::Value = serde_json::from_slice(&std::fs::read(
        root.join(format!("{name}-attempt/process-exit.json")),
    )?)?;
    assert_eq!(exit["unresolved_cleanup"], true, "{exit}");
    Ok(exit["retention"].clone())
}
/// A supervisor signal that arrives while the guardian retains custody, and so
/// after or during its cleanup, ends the guardian within a bound: the reactor
/// keeps the signal even when a pacing wait drains it (#3585). The exit stays
/// unresolved, names why and keeps the escapee for reconcile.
#[cfg(target_os = "macos")]
fn sigterm_during_retained_custody_ends_the_guardian_and_releases_the_writer(
    root: &Path,
) -> Result<()> {
    let (stream, escapee) = retain_unstoppable_escapee(root, "sigterm", CapturePlan::default())?;
    let writer = root.join("sigterm-writer");
    let guardian = reservation_identity(&writer, "guardian")?;
    let signalled = Instant::now();
    fixture::signal_recorded_process(&guardian, libc::SIGTERM)?;
    let clock = SystemClock::new();
    let released = Directory::open_anchor(&writer)?.lock(
        OsStr::new("writer.lock"),
        LockMode::Exclusive,
        budget_seconds(&clock, GUARDIAN_SIGNAL_RELEASE.as_secs() + 5)?,
        &CancelToken::new(),
        &clock,
    )?;
    let waited = signalled.elapsed();
    assert!(
        waited < GUARDIAN_SIGNAL_RELEASE,
        "writer released {waited:?} after SIGTERM"
    );
    drop(released);
    let status =
        fixture::guardian_exit_status(u32::try_from(guardian.pid)?, Duration::from_secs(5))?;
    assert_eq!(
        status.code(),
        Some(0),
        "guardian exited abnormally: {status}"
    );
    wait_for_identity_absence(&guardian)?;
    let retention = published_retention(root, "sigterm")?;
    assert_eq!(retention["guardian"]["pid"], guardian.pid, "{retention}");
    assert_eq!(
        retention["ended"]["reason"], "supervisor_signal",
        "{retention}"
    );
    assert_eq!(retention["ended"]["blocker"], "stop_refused", "{retention}");
    // Ending retention signals nothing: the escapee is left for reconcile.
    assert_eq!(process_identity(escapee.pid)?, escapee);
    drop(stream);
    wait_for_identity_absence(&escapee)?;
    Ok(())
}
/// A SIGTERM that lands during cleanup, after the provider exits and before
/// the exit is published, still ends the guardian within the bound: cleanup's
/// pacing pauses drain the signal edge, and the reactor keeps it (#3585).
#[cfg(target_os = "macos")]
fn sigterm_during_cleanup_ends_the_guardian_and_releases_the_writer(root: &Path) -> Result<()> {
    let (stream, escapee, handle) = launch_unstoppable_escapee(
        root,
        "midclean",
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: MID_CLEANUP_GRACE_MS,
            ..CapturePlan::default()
        },
    )?;
    let writer = root.join("midclean-writer");
    let guardian = reservation_identity(&writer, "guardian")?;
    let provider = reservation_identity(&writer, "provider")?;
    // The guardian reaps the provider only after cleanup, so its zombie marks
    // the cleanup window; the exit is not yet published.
    wait_for_zombie(&provider)?;
    assert!(
        !root.join("midclean-attempt/process-exit.json").exists(),
        "the exit was published before the signal"
    );
    let signalled = Instant::now();
    fixture::signal_recorded_process(&guardian, libc::SIGTERM)?;
    let clock = SystemClock::new();
    let released = Directory::open_anchor(&writer)?.lock(
        OsStr::new("writer.lock"),
        LockMode::Exclusive,
        budget_seconds(&clock, GUARDIAN_SIGNAL_RELEASE.as_secs() + 5)?,
        &CancelToken::new(),
        &clock,
    )?;
    let waited = signalled.elapsed();
    assert!(
        waited < GUARDIAN_SIGNAL_RELEASE,
        "writer released {waited:?} after a mid-cleanup SIGTERM"
    );
    drop(released);
    let status =
        fixture::guardian_exit_status(u32::try_from(guardian.pid)?, Duration::from_secs(5))?;
    assert_eq!(
        status.code(),
        Some(0),
        "guardian exited abnormally: {status}"
    );
    wait_for_identity_absence(&guardian)?;
    let exit = exited(&handle)?;
    assert!(exit.unresolved_cleanup, "{exit:?}");
    let retention = published_retention(root, "midclean")?;
    assert_eq!(
        retention["ended"]["reason"], "supervisor_signal",
        "{retention}"
    );
    assert_eq!(retention["ended"]["blocker"], "stop_refused", "{retention}");
    assert_eq!(process_identity(escapee.pid)?, escapee);
    drop(stream);
    wait_for_identity_absence(&escapee)?;
    Ok(())
}
/// Retention past its configured limit records the unresolved processes and
/// the blocker on the exit, then the guardian exits with the typed failure and
/// its writer lock falls. Nothing is signalled or removed (#3585).
#[cfg(target_os = "macos")]
fn retention_past_its_limit_exits_with_the_typed_outcome(root: &Path) -> Result<()> {
    let (stream, escapee) = retain_unstoppable_escapee(
        root,
        "limit",
        CapturePlan {
            retained_custody_ms: RETENTION_LIMIT_MS,
            ..CapturePlan::default()
        },
    )?;
    let writer = root.join("limit-writer");
    let guardian = reservation_identity(&writer, "guardian")?;
    let status =
        fixture::guardian_exit_status(u32::try_from(guardian.pid)?, Duration::from_secs(10))?;
    assert_eq!(
        status.code(),
        Some(i32::from(provenant_records::Outcome::Timeout.exit_code())),
        "a retention limit exits as a timeout, not a supervisor fault: {status}"
    );
    wait_for_identity_absence(&guardian)?;
    let clock = SystemClock::new();
    let _released = Directory::open_anchor(&writer)?.lock(
        OsStr::new("writer.lock"),
        LockMode::Exclusive,
        budget(&clock)?,
        &CancelToken::new(),
        &clock,
    )?;
    let retention = published_retention(root, "limit")?;
    assert_eq!(retention["guardian"]["pid"], guardian.pid, "{retention}");
    assert_eq!(retention["limit_ms"], RETENTION_LIMIT_MS, "{retention}");
    assert_eq!(retention["ended"]["reason"], "limit_reached", "{retention}");
    assert_eq!(retention["ended"]["blocker"], "stop_refused", "{retention}");
    assert!(
        retention["ended"]["retained_ms"]
            .as_u64()
            .is_some_and(|retained| retained >= RETENTION_LIMIT_MS),
        "{retention}"
    );
    let exit: serde_json::Value = serde_json::from_slice(&std::fs::read(
        root.join("limit-attempt/process-exit.json"),
    )?)?;
    assert_eq!(
        exit["unresolved_pids"],
        serde_json::json!([escapee.pid]),
        "{exit}"
    );
    // The escapee is left for reconcile, unsignalled.
    assert_eq!(process_identity(escapee.pid)?, escapee);
    drop(stream);
    wait_for_identity_absence(&escapee)?;
    Ok(())
}
/// A signalled guardian runs one bounded stop, publishes and exits. Loaded CI
/// hosts stretch the stop's census passes, so the bound is generous; the
/// defect it guards against held the lock for hours.
#[cfg(target_os = "macos")]
const GUARDIAN_SIGNAL_RELEASE: Duration = Duration::from_millis(10_000);
/// The descendant grace for the mid-cleanup signal test: long enough that a
/// SIGTERM sent once the provider has exited lands inside cleanup.
#[cfg(target_os = "macos")]
const MID_CLEANUP_GRACE_MS: u64 = 2_000;
#[cfg(target_os = "macos")]
const RETENTION_LIMIT_MS: u64 = 300;
/// Retained custody releases the writer soon after the last process blocking
/// settlement exits. Its exit must wake the guardian whether it lands in a
/// stop's exit wait, between a census and its watch, or in the idle wait.
#[cfg(target_os = "macos")]
fn retained_custody_releases_the_writer_soon_after_the_last_blocker_exits(
    root: &Path,
) -> Result<()> {
    let (stream, escapee) = retain_unstoppable_escapee(root, "release", CapturePlan::default())?;
    // Its socket closing ends the escapee, at once and with no signal.
    drop(stream);
    wait_for_identity_absence(&escapee)?;
    let last_blocker_gone = Instant::now();
    let clock = SystemClock::new();
    let _released = Directory::open_anchor(&root.join("release-writer"))?.lock(
        OsStr::new("writer.lock"),
        LockMode::Exclusive,
        budget(&clock)?,
        &CancelToken::new(),
        &clock,
    )?;
    let waited = last_blocker_gone.elapsed();
    assert!(
        waited < RELEASE_AFTER_LAST_BLOCKER,
        "writer released {waited:?} after the last blocker exited"
    );
    Ok(())
}
#[cfg(target_os = "macos")]
fn unsandboxed_detached_service_does_not_block_settlement(root: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(root.join("PROVENANT_STATE_DIR"))?;
    std::fs::write(
        root.join("PROVENANT_STATE_DIR/s2-provider-exit-first"),
        b"gate",
    )?;
    std::fs::write(
        root.join("PROVENANT_STATE_DIR/s2-wait-for-reparent"),
        b"gate",
    )?;
    let ready_path = root.join("native-detached.sock");
    let listener = UnixListener::bind(&ready_path)?;
    let (_writer, handle) = start(
        root,
        "native-detached",
        "s2-detach-provider",
        &[ready_path.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut stream = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut stream, b'R')?;
    let service = process_identity(read_pid_line(&mut stream)?)?;
    assert_eq!(service.session_id, service.pid);
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::write(
        state.join("s2-detach-service-pid.tmp"),
        service.pid.to_string(),
    )?;
    std::fs::rename(
        state.join("s2-detach-service-pid.tmp"),
        state.join("s2-detach-service-pid"),
    )?;
    let exit = exited(&handle)?;
    assert!(
        root.join("PROVENANT_STATE_DIR/s2-reparent-observed")
            .is_file()
    );
    assert!(!exit.unresolved_cleanup, "{exit:?}");
    // No sandbox mark or ancestry gives cleanup authority over this service.
    assert_eq!(process_identity(service.pid)?, service);
    drop(stream);
    wait_for_identity_absence(&service)?;
    Ok(())
}
#[cfg(target_os = "macos")]
fn detached_descendant_in_the_attempt_sandbox_is_found_and_ended(root: &Path) -> Result<()> {
    let ready_path = root.join("mark-ready.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let (_writer, handle) = start(
        root,
        "mark",
        "s2-detach-provider",
        &[
            ready_path.into_os_string(),
            scope().attempt.sandbox_lookup_name().into(),
        ],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut stream, b'R')?;
    let descendant = process_identity(read_pid_line(&mut stream)?)?;
    assert_eq!(descendant.session_id, descendant.pid);
    // The descendant ignores TERM and left the group before any census; its
    // inherited sandbox is the only way cleanup can reach it. It must be gone before a clean settle.
    let exit = exited(&handle)?;
    assert!(!exit.unresolved_cleanup, "{exit:?}");
    assert!(exit.unresolved_pids.is_empty(), "{exit:?}");
    wait_for_identity_absence(&descendant)?;
    Ok(())
}
fn cancel_kills_the_whole_group_and_settles(root: &Path) -> Result<()> {
    let ready_path = root.join("group-ready.sock");
    let gate_path = root.join("group-gate.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let gate_listener = UnixListener::bind(&gate_path)?;
    let (_writer, handle) = start(
        root,
        "group",
        "s2-group-provider",
        &[ready_path.into_os_string(), gate_path.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    // The child ignores TERM and shares the provider's process group.
    let mut child_stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut child_stream, b'R')?;
    let child = process_identity(read_pid_line(&mut child_stream)?)?;
    let mut gate = fixture::fixture_accept(&gate_listener, Duration::from_secs(5))?;
    byte(&mut gate, b'R')?;
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::Requested
    );
    // The provider stays gated, so cancellation (not a natural exit) ends it.
    let exit = exited(&handle)?;
    drop(gate);
    assert_eq!(exit.stop_reason, Some(StopReason::ExplicitCancellation));
    assert!(!exit.unresolved_cleanup, "{exit:?}");
    assert!(exit.unresolved_pids.is_empty());
    wait_for_identity_absence(&child)?;
    Ok(())
}
fn natural_exit_ends_same_group_leftovers_and_settles(root: &Path) -> Result<()> {
    let ready_path = root.join("left-ready.sock");
    let gate_path = root.join("left-gate.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let gate_listener = UnixListener::bind(&gate_path)?;
    let (_writer, handle) = start(
        root,
        "left",
        "s2-group-provider",
        &[ready_path.into_os_string(), gate_path.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    // The child ignores TERM and shares the provider's process group.
    let mut child_stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut child_stream, b'R')?;
    let child = process_identity(read_pid_line(&mut child_stream)?)?;
    let mut gate = fixture::fixture_accept(&gate_listener, Duration::from_secs(5))?;
    byte(&mut gate, b'R')?;
    // The provider exits on its own; cleanup must still end the leftover.
    drop(gate);
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, None, "{exit:?}");
    assert!(!exit.unresolved_cleanup, "{exit:?}");
    assert!(exit.unresolved_pids.is_empty());
    wait_for_identity_absence(&child)?;
    Ok(())
}
fn cancel_after_unresolved_exit_republishes_a_settled_exit(root: &Path) -> Result<()> {
    let ready_path = root.join("late-ready.sock");
    let gate_path = root.join("late-gate.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let gate_listener = UnixListener::bind(&gate_path)?;
    let (_writer, handle) = start(
        root,
        "late",
        "s2-group-provider",
        &[ready_path.into_os_string(), gate_path.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut child_stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut child_stream, b'R')?;
    let child = process_identity(read_pid_line(&mut child_stream)?)?;
    let mut gate = fixture::fixture_accept(&gate_listener, Duration::from_secs(5))?;
    byte(&mut gate, b'R')?;
    // The provider exits on its own, leaving the TERM-ignoring child behind.
    drop(gate);
    let first = exited(&handle)?;
    // A live detached descendant can keep the attempt fenced.
    if first.unresolved_cleanup {
        assert!(first.unresolved_pids.contains(&child.pid), "{first:?}");
        assert_eq!(
            stop(&handle, StopReason::ExplicitCancellation)?,
            StopReceipt::Requested
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let settled = loop {
            let exit = exited(&handle)?;
            if !exit.unresolved_cleanup {
                break exit;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("cancel did not settle the exit").into());
            }
            wait_step(deadline);
        };
        assert_eq!(settled.stop_reason, Some(StopReason::ExplicitCancellation));
        assert!(settled.unresolved_pids.is_empty());
    }
    wait_for_identity_absence(&child)?;
    Ok(())
}

struct FileChildRegistry {
    home: PathBuf,
}
impl ChildRegistry for FileChildRegistry {
    fn registered_children(&self) -> io::Result<Vec<RegisteredChild>> {
        if self.home.join(S2_UNREADABLE_CHILD_REGISTRY).is_file() {
            return Err(io::Error::other("child registry unavailable"));
        }
        if let Some(state_dir) = std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from)
            && state_dir.join(S2_IGNORE_CHILD_REGISTRY).is_file()
        {
            std::fs::write(
                state_dir.join(S2_SUPPRESSED_REGISTRY_READ),
                b"stale-census registry snapshot",
            )?;
            // Consume the gate here, before the guardian can take another
            // census. A persistent gate would let later retained-custody
            // looks miss the late owner too, so the guardian would signal it
            // and settle instead of leaving cleanup unresolved. The caller
            // only needs the stale census to see a suppressed registry once.
            std::fs::remove_file(state_dir.join(S2_IGNORE_CHILD_REGISTRY))?;
            return Ok(Vec::new());
        }
        let identity_path = self.home.join("s2-owner.json");
        let bytes = match std::fs::read(identity_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let identity: ProcessIdentity = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let custody =
            FileHandle::open_source(&self.home.join("s2-owner.lock")).map_err(io::Error::other)?;
        let registered = RegisteredChild::new(identity, custody).map_err(io::Error::other)?;
        let reads_path = self.home.join("s2-registry-reads");
        let reads = std::fs::read_to_string(&reads_path)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_add(1);
        std::fs::write(reads_path, reads.to_string())?;
        Ok(vec![registered])
    }
}

fn nested_owner_stays_protected_when_native_custody_proof_is_uncertain(root: &Path) -> Result<()> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    let ready_path = root.join("owner-ready-s2.sock");
    let gate_path = root.join("owner-gate-s2.sock");
    let ready_listener = UnixListener::bind(&ready_path)?;
    let gate_listener = UnixListener::bind(&gate_path)?;
    let (_writer, handle) = start(
        root,
        "nested-owner",
        "s2-registered-provider",
        &[ready_path.into_os_string(), gate_path.into_os_string()],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut owner = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut owner, b'R')?;
    let bytes = std::fs::read(home.join("s2-owner.json"))?;
    let identity: ProcessIdentity = serde_json::from_slice(&bytes)?;
    let mut gate = fixture::fixture_accept(&gate_listener, Duration::from_secs(5))?;
    byte(&mut gate, b'R')?;
    wait_for_descendant(
        &root
            .join("nested-owner-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json"),
        &identity,
    )?;
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::Requested
    );
    // An idle guardian need not repeat its census. Cancellation and cleanup
    // revisit the registration while the nested owner's custody stays held.
    wait_for_registry_reads(&home, 2)?;
    drop(gate);
    let exit = exited(&handle)?;
    assert!(exit.unresolved_cleanup);
    let clock = SystemClock::new();
    assert!(
        Directory::open_anchor(&home)?
            .lock(
                OsStr::new("s2-owner.lock"),
                LockMode::Exclusive,
                WaitBudget::cli(provenant_core::Clock::mono_now(&clock), 1)?,
                &CancelToken::new(),
                &clock,
            )
            .is_err()
    );
    drop(owner);
    wait_for_identity_absence(&identity)?;
    Ok(())
}

fn stale_complete_census_does_not_signal_a_late_shared_group_owner(root: &Path) -> Result<()> {
    let state_dir = root.join("PROVENANT_STATE_DIR");
    let home = root.join("HOME");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::create_dir_all(&home)?;
    std::fs::write(state_dir.join(S2_CENSUS_GATE_ONCE), b"pause first census")?;
    std::fs::write(
        state_dir.join(S2_IGNORE_CHILD_REGISTRY),
        b"hide late registration",
    )?;

    let owner_ready_path = root.join("late-owner-ready.sock");
    let launch_gate_path = root.join("late-owner-launch.sock");
    let hold_gate_path = root.join("late-owner-hold.sock");
    let owner_ready_listener = UnixListener::bind(&owner_ready_path)?;
    let launch_gate_listener = UnixListener::bind(&launch_gate_path)?;
    let hold_gate_listener = UnixListener::bind(&hold_gate_path)?;
    let (_writer, handle) = start(
        root,
        "late-owner",
        "s2-late-registered-provider",
        &[
            owner_ready_path.into_os_string(),
            launch_gate_path.into_os_string(),
            hold_gate_path.into_os_string(),
        ],
        CapturePlan {
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;

    let mut launch_gate = fixture::fixture_accept(&launch_gate_listener, Duration::from_secs(5))?;
    byte(&mut launch_gate, b'R')?;
    wait_for_file(&state_dir.join(S2_CENSUS_PAUSED))?;
    drop(launch_gate);

    let mut owner_channel = fixture::fixture_accept(&owner_ready_listener, Duration::from_secs(5))?;
    byte(&mut owner_channel, b'R')?;
    let owner_bytes = std::fs::read(home.join("s2-owner.json"))?;
    let owner: ProcessIdentity = serde_json::from_slice(&owner_bytes)?;
    let reservation_bytes = std::fs::read(
        root.join("late-owner-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json"),
    )?;
    let reservation: serde_json::Value = serde_json::from_slice(&reservation_bytes)?;
    let provider: ProcessIdentity = serde_json::from_value(
        reservation
            .get("provider")
            .filter(|identity| !identity.is_null())
            .cloned()
            .ok_or_else(|| io::Error::other("provider identity was not published"))?,
    )?;
    assert_eq!(
        owner.group_id, provider.group_id,
        "owner shares provider PGID"
    );
    assert_eq!(owner.session_id, provider.session_id);

    let mut hold_gate = fixture::fixture_accept(&hold_gate_listener, Duration::from_secs(5))?;
    byte(&mut hold_gate, b'R')?;
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::Requested
    );
    std::fs::write(state_dir.join(S2_CENSUS_RELEASE), b"resume old snapshot")?;
    // The registry consumes its own suppression gate once, so no later
    // guardian census can race this test into hiding the late owner again.
    wait_for_file(&state_dir.join(S2_SUPPRESSED_REGISTRY_READ))?;

    let exit = exited(&handle)?;
    assert!(exit.unresolved_cleanup);
    let clock = SystemClock::new();
    assert!(
        Directory::open_anchor(&home)?
            .lock(
                OsStr::new("s2-owner.lock"),
                LockMode::Exclusive,
                WaitBudget::cli(provenant_core::Clock::mono_now(&clock), 1)?,
                &CancelToken::new(),
                &clock,
            )
            .is_err(),
        "late healthy owner must retain its custody lock"
    );

    drop(owner_channel);
    drop(hold_gate);
    wait_for_identity_absence(&owner)?;
    Ok(())
}

/// Waits for the guardian to record `field`, since a fixture can signal
/// readiness before the guardian republishes its reservation.
fn reservation_identity(writer_path: &Path, field: &str) -> Result<ProcessIdentity> {
    let path = writer_path
        .join(scope().attempt.to_string())
        .join("reservation.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        if let Some(identity) = value.get(field).filter(|identity| !identity.is_null()) {
            return serde_json::from_value(identity.clone()).map_err(Into::into);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("reservation omitted {field} identity")).into());
        }
        wait_step(deadline);
    }
}

fn assert_peer_open(stream: &mut UnixStream) -> Result<()> {
    stream.set_nonblocking(true)?;
    let mut byte = [0];
    let result = stream.read(&mut byte);
    stream.set_nonblocking(false)?;
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Ok(0) => Err(io::Error::other("provider closed its control socket").into()),
        Ok(_) => Err(io::Error::other("provider wrote unexpected control data").into()),
        Err(error) => Err(error.into()),
    }
}

fn checkpoint_enospc_setup(root: &Path) -> Result<PathBuf> {
    let state_dir = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::write(
        state_dir.join(fixture::S2_EXIT_PUBLICATION_CONFIG),
        b"enospc-post-link-sync-v1\n",
    )?;
    std::fs::write(
        state_dir.join(fixture::S2_PROCESS_CHECKPOINT_ENOSPC),
        b"inject checkpoint ENOSPC",
    )?;
    Ok(state_dir)
}

fn checkpoint_failure_preserves_terminal_publication(root: &Path) -> Result<()> {
    let state_dir = checkpoint_enospc_setup(root)?;
    let socket = root.join("terminal-checkpoint.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "terminal-checkpoint",
        "terminal-blocked",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    wait_for_file(&state_dir.join(fixture::S2_PROCESS_CHECKPOINT_FAILED))?;
    assert_peer_open(&mut held)?;
    drop(held);

    let exit = exited(&handle)?;
    assert!(
        exit.terminal_observed,
        "terminal frame must survive checkpoint failure"
    );
    assert_eq!(exit.stop_reason, None);
    assert!(exit.delivered_signals.is_empty());
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    assert!(
        root.join("terminal-checkpoint-attempt/process-exit.json")
            .is_file()
    );
    Ok(())
}

fn checkpoint_enospc_while_provider_lives_never_signals_it(root: &Path) -> Result<()> {
    let state_dir = checkpoint_enospc_setup(root)?;
    let socket = root.join("checkpoint-live.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "checkpoint-live",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    wait_for_file(&state_dir.join(fixture::S2_PROCESS_CHECKPOINT_FAILED))?;
    assert_peer_open(&mut held)?;
    drop(held);

    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, None);
    assert!(exit.delivered_signals.is_empty());
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    Ok(())
}

fn guardian_signal_requests_provider_stop(root: &Path, signal: i32, label: &str) -> Result<()> {
    let socket = root.join(format!("guardian-{label}.sock"));
    let listener = UnixListener::bind(&socket)?;
    let name = format!("guardian-{label}");
    let (_writer, handle) = start(
        root,
        &name,
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let writer = root.join(format!("{name}-writer"));
    let guardian = reservation_identity(&writer, "guardian")?;
    fixture::signal_recorded_process(&guardian, signal)?;

    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, Some(StopReason::SupervisorSignal));
    assert!(exit.delivered_signals.contains(&i64::from(libc::SIGTERM)));
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Signal(i64::from(
            libc::SIGKILL
        )))
    );
    let status =
        fixture::guardian_exit_status(u32::try_from(guardian.pid)?, Duration::from_secs(5))?;
    assert_eq!(
        status.code(),
        Some(0),
        "guardian exited abnormally: {status}"
    );
    wait_for_identity_absence(&guardian)?;
    Ok(())
}

/// Each terminating signal takes the supervisor's stop path, not a default one.
fn guardian_signals_use_supervisor_signal_path(root: &Path) -> Result<()> {
    for (signal, label) in [
        (libc::SIGTERM, "term"),
        (libc::SIGINT, "int"),
        (libc::SIGHUP, "hup"),
    ] {
        guardian_signal_requests_provider_stop(root, signal, label)?;
    }
    Ok(())
}

fn wait_for_zombie(identity: &ProcessIdentity) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fixture::RecordedBootObserver.observe(identity.pid) {
            ProcessObservation::Present(fact) if fact.identity == *identity && fact.zombie => {
                return Ok(());
            }
            ProcessObservation::Absent => return Ok(()),
            _ if Instant::now() < deadline => {
                wait_step(deadline);
            }
            other => {
                return Err(io::Error::other(format!("provider did not exit: {other:?}")).into());
            }
        }
    }
}

fn natural_exit_races_cancel(root: &Path) -> Result<()> {
    let state_dir = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::write(state_dir.join(S2_CENSUS_GATE_ONCE), b"hold guardian census")?;
    let socket = root.join("natural-cancel-race.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "natural-cancel-race",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    wait_for_file(&state_dir.join(S2_CENSUS_PAUSED))?;

    let provider = reservation_identity(&root.join("natural-cancel-race-writer"), "provider")?;
    assert_eq!(
        stop(&handle, StopReason::ExplicitCancellation)?,
        StopReceipt::Requested
    );
    drop(held);
    wait_for_zombie(&provider)?;
    std::fs::write(
        state_dir.join(S2_CENSUS_RELEASE),
        b"resume after natural exit",
    )?;

    let exit = exited(&handle)?;
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    assert_eq!(exit.stop_reason, None);
    assert!(exit.delivered_signals.is_empty());
    Ok(())
}

fn bounded_reap(child: &mut std::process::Child) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(io::Error::other("fixture did not reap").into());
        }
        wait_step(end);
    }
}
fn owner_death_keeps_guardian_and_writer_live(root: &Path) -> Result<()> {
    let listener = UnixListener::bind(root.join("orphan.sock"))?;
    let owner_listener = UnixListener::bind(root.join("owner-ready.sock"))?;
    let mut owner = fixture::ChildGuard::new(fixture::command("s2-owner", root)?.spawn()?);
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let mut ready = fixture::fixture_accept(&owner_listener, Duration::from_secs(5))?;
    byte(&mut ready, b'R')?;
    owner.kill()?;
    bounded_reap(&mut owner)?;
    drop(ready);
    let clock = SystemClock::new();
    let lock = Directory::open_anchor(&root.join("orphan-writer"))?.lock(
        OsStr::new("writer.lock"),
        provenant_os::fs::LockMode::Exclusive,
        WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
        &CancelToken::new(),
        &clock,
    );
    assert!(matches!(
        lock,
        Err(provenant_os::fs::FsError::LockTimeout { .. })
    ));
    assert!(!root.join("orphan-attempt/process-exit.json").exists());
    drop(held);
    let handle = reattach(
        Directory::open_anchor(&root.join("orphan-attempt"))?,
        scope(),
    )?;
    assert_eq!(
        exited(&handle)?.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    let guardian = reservation_identity(&root.join("orphan-writer"), "guardian")?;
    wait_for_identity_absence(&guardian)?;
    assert!(matches!(
        fixture::acquire_writer(
            Directory::open_anchor(&root.join("orphan-writer"))?,
            scope(),
            budget(&clock)?,
            &CancelToken::new(),
            &clock
        ),
        Err(CustodyError::Fenced)
    ));
    Ok(())
}
fn guardian_exits_after_owner_and_tracked_descendant_are_gone(root: &Path) -> Result<()> {
    let ready_listener = UnixListener::bind(root.join("orphan-descendant.sock"))?;
    let gate_listener = UnixListener::bind(root.join("orphan-provider.sock"))?;
    let owner_listener = UnixListener::bind(root.join("owner-ready.sock"))?;
    let mut owner = fixture::ChildGuard::new(fixture::command("s2-owner-tree", root)?.spawn()?);
    let mut descendant_stream = fixture::fixture_accept(&ready_listener, Duration::from_secs(5))?;
    byte(&mut descendant_stream, b'R')?;
    let descendant = process_identity(read_pid_line(&mut descendant_stream)?)?;
    let mut provider_stream = fixture::fixture_accept(&gate_listener, Duration::from_secs(5))?;
    byte(&mut provider_stream, b'R')?;
    let mut owner_stream = fixture::fixture_accept(&owner_listener, Duration::from_secs(5))?;
    byte(&mut owner_stream, b'R')?;
    let writer = root.join("orphan-tree-writer");
    wait_for_descendant(
        &writer
            .join(scope().attempt.to_string())
            .join("reservation.json"),
        &descendant,
    )?;
    let guardian = reservation_identity(&writer, "guardian")?;
    owner.kill()?;
    bounded_reap(&mut owner)?;
    drop(owner_stream);
    drop(provider_stream);
    let handle = reattach(
        Directory::open_anchor(&root.join("orphan-tree-attempt"))?,
        scope(),
    )?;
    // Whether cleanup ended the descendant first is platform policy; the
    // guardian outlives neither it nor the owner.
    let _first = exited(&handle)?;
    drop(descendant_stream);
    wait_for_identity_absence(&descendant)?;
    wait_for_identity_absence(&guardian)?;
    let settled = exited(&handle)?;
    assert!(!settled.unresolved_cleanup, "{settled:?}");
    Ok(())
}
fn guardian_retires_after_each_writer_artifact_removal(root: &Path) -> Result<()> {
    let cases = [
        ("evidence", true, false, false),
        ("lock", false, true, false),
        ("writer-state", true, true, false),
        ("lock-directory", true, true, true),
    ];
    for (name, remove_evidence, remove_lock, remove_directory) in cases {
        let case_root = root.join(name);
        std::fs::create_dir(&case_root)?;
        orphan_with_removed_writer_state(
            &case_root,
            remove_evidence,
            remove_lock,
            remove_directory,
        )?;
    }
    Ok(())
}
fn orphan_with_removed_writer_state(
    root: &Path,
    remove_evidence: bool,
    remove_lock: bool,
    remove_directory: bool,
) -> Result<()> {
    let descendant_listener = UnixListener::bind(root.join("orphan-descendant.sock"))?;
    let provider_listener = UnixListener::bind(root.join("orphan-provider.sock"))?;
    let owner_listener = UnixListener::bind(root.join("owner-ready.sock"))?;
    let mut owner = fixture::ChildGuard::new(fixture::command("s2-owner-tree", root)?.spawn()?);
    let mut descendant_stream =
        fixture::fixture_accept(&descendant_listener, Duration::from_secs(5))?;
    byte(&mut descendant_stream, b'R')?;
    let descendant = process_identity(read_pid_line(&mut descendant_stream)?)?;
    let mut provider_stream = fixture::fixture_accept(&provider_listener, Duration::from_secs(5))?;
    byte(&mut provider_stream, b'R')?;
    let mut owner_stream = fixture::fixture_accept(&owner_listener, Duration::from_secs(5))?;
    byte(&mut owner_stream, b'R')?;
    let writer = root.join("orphan-tree-writer");
    let evidence = writer.join(scope().attempt.to_string());
    wait_for_descendant(&evidence.join("reservation.json"), &descendant)?;
    let guardian = reservation_identity(&writer, "guardian")?;
    let provider = reservation_identity(&writer, "provider")?;
    // Preserve only a fixture cleanup record if a later assertion fails.
    let cleanup_record = root.join("cleanup-record");
    std::fs::create_dir(&cleanup_record)?;
    std::fs::copy(
        evidence.join("reservation.json"),
        cleanup_record.join("reservation.json"),
    )?;
    if remove_evidence {
        std::fs::remove_dir_all(&evidence)?;
    }
    if remove_directory {
        std::fs::remove_dir_all(&writer)?;
    } else if remove_lock {
        std::fs::remove_file(writer.join("writer.lock"))?;
    }
    owner.kill()?;
    bounded_reap(&mut owner)?;
    drop(owner_stream);
    drop(provider_stream);
    wait_for_identity_absence(&provider)?;
    // The guardian must still be the recorded process once the owner is gone.
    // Derive its identity through the bounded wait so a transient native read
    // cannot fail this invariant, then assert the identity the reservation gave.
    assert_eq!(process_identity(guardian.pid)?, guardian);
    if !remove_lock {
        assert!(
            Directory::open_anchor(&writer)?
                .try_lock(OsStr::new("writer.lock"), LockMode::Exclusive)
                .is_err()
        );
    }
    drop(descendant_stream);
    wait_for_identity_absence(&descendant)?;
    wait_for_identity_absence(&guardian)?;
    if remove_evidence {
        assert!(!root.join("orphan-tree-attempt/process-exit.json").exists());
    } else {
        let handle = reattach(
            Directory::open_anchor(&root.join("orphan-tree-attempt"))?,
            scope(),
        )?;
        assert!(
            exited(&handle)?.unresolved_cleanup,
            "the missing lock must keep the fence unresolved"
        );
        assert!(evidence.join("reservation.json").exists());
    }
    Ok(())
}
fn retry_is_busy_while_a_descendant_of_a_killed_guardian_is_alive(root: &Path) -> Result<()> {
    let descendant_socket = root.join("descendant.sock");
    let provider_socket = root.join("provider.sock");
    let descendant_listener = UnixListener::bind(&descendant_socket)?;
    let provider_listener = UnixListener::bind(&provider_socket)?;
    let (writer, _handle) = start(
        root,
        "inherited",
        "writer-lock-provider",
        &[
            descendant_socket.into_os_string(),
            provider_socket.into_os_string(),
        ],
        CapturePlan::default(),
    )?;
    let mut descendant_gate =
        fixture::fixture_accept(&descendant_listener, Duration::from_secs(5))?;
    byte(&mut descendant_gate, b'R')?;
    let descendant = process_identity(read_pid_line(&mut descendant_gate)?)?;
    let mut provider_gate = fixture::fixture_accept(&provider_listener, Duration::from_secs(5))?;
    byte(&mut provider_gate, b'R')?;
    let writer_path = root.join("inherited-writer");
    let guardian = reservation_identity(&writer_path, "guardian")?;
    let provider = reservation_identity(&writer_path, "provider")?;
    drop(writer);
    fixture::signal_recorded_process(&guardian, libc::SIGKILL)?;
    wait_for_identity_absence(&guardian)?;
    drop(provider_gate);
    wait_for_identity_absence(&provider)?;
    let clock = SystemClock::new();
    let retry = Scope {
        attempt: AttemptId::from_bytes([9; 16]),
        ..scope()
    };
    let admit = |budget| {
        fixture::acquire_writer(
            Directory::open_anchor(&writer_path)?,
            retry,
            budget,
            &CancelToken::new(),
            &clock,
        )
    };
    assert!(matches!(
        admit(WaitBudget::nonblocking(provenant_core::Clock::mono_now(
            &clock
        ))),
        Err(CustodyError::Fenced)
    ));
    assert!(!root.join("inherited-attempt/process-exit.json").exists());
    drop(descendant_gate);
    wait_for_identity_absence(&descendant)?;
    // Descriptor closure cannot clear an unresolved durable reservation.
    assert!(matches!(admit(budget(&clock)?), Err(CustodyError::Fenced)));
    assert!(
        writer_path
            .join(scope().attempt.to_string())
            .join("reservation.json")
            .exists()
    );
    Ok(())
}

fn guardian_loss_never_invents_exit_or_releases_the_reservation(root: &Path) -> Result<()> {
    // Spec: docs/specs/run-settlement.md#guardian-loss-proof
    // The provider's crash frame is decoded as an immediate guardian exit. Hold
    // that frame until a complete census is durable, so the proof observes a
    // guardian lost only after the census it had to establish.
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(S2_FAST_CENSUS), b"fast")?;
    let writer_path = root.join("crash-writer");
    let reservation = writer_path
        .join(scope().attempt.to_string())
        .join("reservation.json");
    let path = root.join("crash.sock");
    let listener = UnixListener::bind(&path)?;
    let (writer, _handle) = start(
        root,
        "crash",
        "crash-guardian-provider",
        &[path.into_os_string(), reservation.clone().into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    drop(writer);
    let clock = SystemClock::new();
    // Guardian loss frees the kernel lease, but never clears the durable fence.
    // Keep the provider alive until its complete census is durable, then
    // exercise guardian loss with a surviving provider.
    wait_for_census_record(&reservation, false)?;
    let provider = process_identity(read_pid_line(&mut held)?)?;
    let locked = acquire_recovery(
        Directory::open_anchor(&writer_path)?,
        scope(),
        WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1)?,
        &CancelToken::new(),
        &clock,
    );
    let locked = locked?;
    assert_eq!(
        fixture::recovery_observation(&locked),
        RecoveryState::Unknown
    );
    assert!(
        locked
            .after_guardian_loss(
                &Directory::open_anchor(&root.join("crash-attempt"))?,
                &fixture::RecordedBootObserver,
                || Ok(true),
            )?
            .is_err(),
        "a surviving provider prevents same-boot loss proof"
    );
    assert!(!root.join("crash-attempt/process-exit.json").exists());
    drop(held);
    wait_for_identity_absence(&provider)?;
    let recovery = acquire_recovery(
        Directory::open_anchor(&root.join("crash-writer"))?,
        scope(),
        budget(&clock)?,
        &CancelToken::new(),
        &clock,
    )?;
    assert_eq!(
        fixture::recovery_observation(&recovery),
        RecoveryState::Unknown
    );
    assert!(!root.join("crash-attempt/process-exit.json").exists());
    let unrelated = tempfile::tempdir_in(root)?;
    assert!(
        recovery
            .verify_settlement(&Directory::open_anchor(unrelated.path())?)
            .is_err()
    );
    let proof = recovery.after_guardian_loss(
        &Directory::open_anchor(&root.join("crash-attempt"))?,
        &fixture::RecordedBootObserver,
        || Ok(true),
    )?;
    assert!(
        proof.is_ok(),
        "the kernel releases the guardian life lock after its death"
    );
    drop(proof);
    assert!(
        root.join("crash-writer")
            .join(scope().attempt.to_string())
            .join("reservation.json")
            .exists()
    );
    Ok(())
}
fn capture_failure_never_requests_a_stop(root: &Path) -> Result<()> {
    let socket = root.join("capture-fault.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "capture-fault",
        "wait-on-socket",
        &[socket.into_os_string()],
        CapturePlan::default(),
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    std::fs::create_dir(root.join("capture-fault-attempt/stdout.log"))?;
    drop(held);
    let exit = exited(&handle)?;
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    assert_eq!(exit.stop_reason, None);
    Ok(())
}
/// A fake provider reports 600 tokens for one call, repeats it, then reports a
/// second 600: the repeat does not count, the second call passes the 1000
/// budget, and the guardian stops the provider with the typed reason.
fn a_fake_provider_passing_the_token_budget_is_stopped(root: &Path) -> Result<()> {
    let socket = root.join("budget.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "budget",
        "usage-blocked",
        &[socket.into_os_string()],
        CapturePlan {
            token_budget: 1000,
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, Some(StopReason::TokenBudget));
    Ok(())
}
/// A warn-only deadline enforces no wall bound: the plan is admitted, the
/// provider launches and it exits on its own.
fn an_unenforced_deadline_launches_without_a_wall_bound(root: &Path) -> Result<()> {
    let (_writer, handle) = start(
        root,
        "unbounded",
        "bytes",
        &[],
        CapturePlan {
            wall_ms: None,
            ..CapturePlan::default()
        },
    )?;
    let exit = exited(&handle)?;
    assert!(!exit.never_spawned, "{exit:?}");
    assert_eq!(exit.stop_reason, None, "{exit:?}");
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0))
    );
    Ok(())
}
fn wall_deadline_is_the_execution_bound(root: &Path) -> Result<()> {
    let socket = root.join("wall.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "wall",
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan {
            wall_ms: Some(1000),
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, Some(StopReason::WallDeadline));
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Signal(9))
    );
    Ok(())
}

/// A host that slept through most of the deadline: the monotonic clock saw a
/// few seconds, the wall clock hours. The attempt still stops as a timeout.
fn a_host_sleep_cannot_extend_the_wall_deadline(root: &Path) -> Result<()> {
    let home = root.join("HOME");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(S2_WALL_JUMP), b"7200")?;
    let socket = root.join("sleep.sock");
    let listener = UnixListener::bind(&socket)?;
    let (_writer, handle) = start(
        root,
        "sleep",
        "socket-blocked",
        &[socket.into_os_string()],
        CapturePlan {
            // An hour of monotonic time would not pass inside this test.
            wall_ms: Some(3_600_000),
            root_flush_ms: 30,
            descendant_grace_ms: 10,
            ..CapturePlan::default()
        },
    )?;
    let mut held = fixture::fixture_accept(&listener, Duration::from_secs(5))?;
    byte(&mut held, b'R')?;
    // The host sleeps: the wall clock moves two hours, the monotonic one not at all.
    std::fs::write(home.join(S2_WALL_JUMP_NOW), b"asleep")?;
    let exit = exited(&handle)?;
    assert_eq!(exit.stop_reason, Some(StopReason::WallDeadline));
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Signal(9))
    );
    Ok(())
}

// Medium: intentionally omit the profile descriptor at the real first exec.
// This does not require Seatbelt; refusal happens before the native backend.
fn profile_transport_pass_failure_never_launches_provider(root: &Path) -> Result<()> {
    let state = root.join("PROVENANT_STATE_DIR");
    std::fs::create_dir(&state)?;
    for (name, fault) in [
        ("guardian", "s2-drop-profile-descriptor"),
        ("provider", "s2-close-provider-profile-descriptor"),
    ] {
        std::fs::write(state.join(fault), b"enabled")?;
        let profile = provenant_supervisor::ProfileFile::create(
            b"(version 1)(allow default)",
            &Directory::open_anchor(root)?,
        )?;
        let marker = root.join(format!("{name}-must-not-launch"));
        let argv = vec![
            "/usr/bin/sandbox-exec".into(),
            "-f".into(),
            profile.path(),
            "/usr/bin/touch".into(),
            marker.clone().into_os_string(),
        ];
        let launched = start_with_profile(
            root,
            name,
            "bytes",
            &[],
            CapturePlan::default(),
            Some((argv, profile)),
        );
        if name == "guardian" {
            let error = launched
                .err()
                .ok_or("profile descriptor loss unexpectedly launched")?;
            assert!(
                error.to_string().contains("sandbox profile transport"),
                "{error}"
            );
            assert!(!root.join(format!("{name}-attempt/launch.json")).exists());
            // The guardian never held the message: the attempt settles as
            // never spawned instead of a fenced, unconfirmed handoff.
            assert!(!error.to_string().contains("remains fenced"), "{error}");
            let exit: serde_json::Value = serde_json::from_slice(&std::fs::read(
                root.join(format!("{name}-attempt/process-exit.json")),
            )?)?;
            assert_eq!(exit["never_spawned"], true, "{exit}");
        } else {
            let (_writer, handle, _) = launched?;
            let exit = exited(&handle)?;
            assert!(exit.never_spawned, "{exit:?}");
            assert_eq!(exit.termination, None);
            assert!(
                exit.warnings
                    .iter()
                    .any(|warning| warning
                        == "sandbox profile transport refused before provider launch"),
                "{exit:?}"
            );
        }
        assert!(!marker.exists());
        std::fs::remove_file(state.join(fault))?;
    }
    Ok(())
}

// Medium native integration: both exec handoffs consume the exact profile and
// preserve its mandatory denial.
fn native_profile_file_survives_both_handoffs(root: &Path) -> Result<()> {
    let probe = std::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output()?;
    if !probe.status.success() {
        provenant_test_support::skip_sandbox_dependent_test(format!(
            "ProbeFailed: guardian profile transport: {}",
            String::from_utf8_lossy(&probe.stderr)
        ))?;
        return Ok(());
    }
    let directory = Directory::open_anchor(root)?;
    let name = "profile";
    let denied = root.join("profile-mandatory");
    let marker = root.join("profile-allowed");
    std::fs::write(&denied, b"mandatory")?;
    let source = format!(
        "(version 1)\n(allow default)\n(deny file-read-data (literal \"{}\"))\n(deny file-write* (literal \"{}\"))\n(allow mach-lookup (global-name \"{}\"))\n",
        denied.display(),
        denied.display(),
        scope().attempt.sandbox_lookup_name()
    );
    let profile = provenant_supervisor::ProfileFile::create(source.as_bytes(), &directory)?;
    let identity = serde_json::to_value(profile.identity())?;
    let argv = vec![
        "/usr/bin/sandbox-exec".into(),
        "-f".into(),
        profile.path(),
        "/bin/sh".into(),
        "-c".into(),
        "if /bin/cat \"$1\"; then exit 21; fi; if printf changed > \"$1\"; then exit 22; fi; printf applied > \"$2\"".into(),
        "probe".into(),
        denied.clone().into_os_string(),
        marker.clone().into_os_string(),
    ];
    let (_writer, handle, _) = start_with_profile(
        root,
        name,
        "bytes",
        &[],
        CapturePlan::default(),
        Some((argv, profile)),
    )?;
    let exit = exited(&handle)?;
    assert_eq!(
        exit.termination,
        Some(provenant_os::exec::Termination::Exit(0)),
        "{exit:?}"
    );
    assert!(!exit.never_spawned);
    assert_eq!(std::fs::read(marker)?, b"applied");
    assert_eq!(std::fs::read(denied)?, b"mandatory");
    let summary: serde_json::Value = serde_json::from_slice(&std::fs::read(
        root.join(format!("{name}-attempt/launch.json")),
    )?)?;
    assert_eq!(summary["profile"], identity);
    assert_eq!(summary["profile"]["bytes"], serde_json::json!(source.len()));
    use sha2::{Digest, Sha256};
    assert_eq!(
        summary["profile"]["sha256"],
        serde_json::json!(Sha256::digest(source.as_bytes()).to_vec())
    );
    Ok(())
}

type Case = (&'static str, fn(&Path) -> Result<()>);
const CASES: &[Case] = &[
    (
        "profile_transport_pass_failure_never_launches_provider",
        profile_transport_pass_failure_never_launches_provider,
    ),
    (
        "native_profile_file_survives_both_handoffs",
        native_profile_file_survives_both_handoffs,
    ),
    (
        "unchanged_census_does_not_publish_tracking",
        unchanged_census_does_not_publish_tracking,
    ),
    (
        "a_fake_provider_passing_the_token_budget_is_stopped",
        a_fake_provider_passing_the_token_budget_is_stopped,
    ),
    (
        "live_census_failure_warns_once",
        live_census_failure_warns_once,
    ),
    (
        "process_watch_failure_records_one_fallback",
        process_watch_failure_records_one_fallback,
    ),
    (
        "live_provider_publishes_initial_checkpoint",
        live_provider_publishes_initial_checkpoint,
    ),
    (
        "held_stop_ignores_lane_written_summary_and_cancel_request",
        held_stop_ignores_lane_written_summary_and_cancel_request,
    ),
    (
        "held_stop_replaces_what_a_lane_left_but_reattach_keeps_a_later_generation",
        held_stop_replaces_what_a_lane_left_but_reattach_keeps_a_later_generation,
    ),
    (
        "reattach_accepts_launch_records_with_and_without_build",
        reattach_accepts_launch_records_with_and_without_build,
    ),
    (
        "descendant_journal_failure_is_reported",
        descendant_journal_failure_is_reported,
    ),
    (
        "writer_is_fenced_after_every_descriptor_closes",
        writer_is_fenced_after_every_descriptor_closes,
    ),
    (
        "held_custody_is_released_only_after_guardian_exit",
        held_custody_is_released_only_after_guardian_exit,
    ),
    (
        "normal_exit_and_terminal_beyond_capture_cap",
        normal_exit_and_terminal_beyond_capture_cap,
    ),
    (
        "cancelled_reader_preserves_healthy_custody_and_cancel_escalates",
        cancelled_reader_preserves_healthy_custody_and_cancel_escalates,
    ),
    (
        "guardian_publishes_typed_steered_stop_and_delivery_ordering",
        guardian_publishes_typed_steered_stop_and_delivery_ordering,
    ),
    (
        "publication_failure_retains_the_lease_and_retries_without_overwrite",
        publication_failure_retains_the_lease_and_retries_without_overwrite,
    ),
    (
        "never_spawned_cancel_is_published",
        never_spawned_cancel_is_published,
    ),
    (
        "terminal_frame_closes_provider_stdin",
        terminal_frame_closes_provider_stdin,
    ),
    (
        "owner_death_keeps_guardian_and_writer_live",
        owner_death_keeps_guardian_and_writer_live,
    ),
    (
        "guardian_exits_after_owner_and_tracked_descendant_are_gone",
        guardian_exits_after_owner_and_tracked_descendant_are_gone,
    ),
    (
        "guardian_retires_after_each_writer_artifact_removal",
        guardian_retires_after_each_writer_artifact_removal,
    ),
    (
        "retry_is_busy_while_a_descendant_of_a_killed_guardian_is_alive",
        retry_is_busy_while_a_descendant_of_a_killed_guardian_is_alive,
    ),
    (
        "guardian_loss_never_invents_exit_or_releases_the_reservation",
        guardian_loss_never_invents_exit_or_releases_the_reservation,
    ),
    (
        "capture_failure_never_requests_a_stop",
        capture_failure_never_requests_a_stop,
    ),
    (
        "wall_deadline_is_the_execution_bound",
        wall_deadline_is_the_execution_bound,
    ),
    (
        "setsid_descendant_is_tracked_before_exit_and_reaped_after_it",
        setsid_descendant_is_tracked_before_exit_and_reaped_after_it,
    ),
    (
        "descendant_stays_attributed_after_parent_exit_and_session_change",
        descendant_stays_attributed_after_parent_exit_and_session_change,
    ),
    (
        "descendant_of_100ms_parent_stays_attributed",
        descendant_of_100ms_parent_stays_attributed,
    ),
    #[cfg(target_os = "macos")]
    (
        "escapee_is_ended_beside_an_unprovable_nested_owner_without_repeated_failures",
        escapee_is_ended_beside_an_unprovable_nested_owner_without_repeated_failures,
    ),
    #[cfg(target_os = "macos")]
    (
        "the_guardian_names_an_unreadable_host_clock_in_its_admission_refusal",
        the_guardian_names_an_unreadable_host_clock_in_its_admission_refusal,
    ),
    #[cfg(target_os = "macos")]
    (
        "escapee_is_ended_with_no_child_registry_and_a_present_holder",
        escapee_is_ended_with_no_child_registry_and_a_present_holder,
    ),
    #[cfg(target_os = "macos")]
    (
        "retained_custody_releases_the_writer_soon_after_the_last_blocker_exits",
        retained_custody_releases_the_writer_soon_after_the_last_blocker_exits,
    ),
    #[cfg(target_os = "macos")]
    (
        "sigterm_during_retained_custody_ends_the_guardian_and_releases_the_writer",
        sigterm_during_retained_custody_ends_the_guardian_and_releases_the_writer,
    ),
    #[cfg(target_os = "macos")]
    (
        "sigterm_during_cleanup_ends_the_guardian_and_releases_the_writer",
        sigterm_during_cleanup_ends_the_guardian_and_releases_the_writer,
    ),
    #[cfg(target_os = "macos")]
    (
        "retention_past_its_limit_exits_with_the_typed_outcome",
        retention_past_its_limit_exits_with_the_typed_outcome,
    ),
    #[cfg(target_os = "macos")]
    (
        "unsandboxed_detached_service_does_not_block_settlement",
        unsandboxed_detached_service_does_not_block_settlement,
    ),
    #[cfg(target_os = "macos")]
    (
        "detached_descendant_in_the_attempt_sandbox_is_found_and_ended",
        detached_descendant_in_the_attempt_sandbox_is_found_and_ended,
    ),
    (
        "cancel_kills_the_whole_group_and_settles",
        cancel_kills_the_whole_group_and_settles,
    ),
    (
        "natural_exit_ends_same_group_leftovers_and_settles",
        natural_exit_ends_same_group_leftovers_and_settles,
    ),
    (
        "cancel_after_unresolved_exit_republishes_a_settled_exit",
        cancel_after_unresolved_exit_republishes_a_settled_exit,
    ),
    (
        "nested_owner_stays_protected_when_native_custody_proof_is_uncertain",
        nested_owner_stays_protected_when_native_custody_proof_is_uncertain,
    ),
    (
        "stale_complete_census_does_not_signal_a_late_shared_group_owner",
        stale_complete_census_does_not_signal_a_late_shared_group_owner,
    ),
    (
        "guardian_signals_use_supervisor_signal_path",
        guardian_signals_use_supervisor_signal_path,
    ),
    (
        "checkpoint_failure_preserves_terminal_publication",
        checkpoint_failure_preserves_terminal_publication,
    ),
    (
        "checkpoint_enospc_while_provider_lives_never_signals_it",
        checkpoint_enospc_while_provider_lives_never_signals_it,
    ),
    (
        "a_host_sleep_cannot_extend_the_wall_deadline",
        a_host_sleep_cannot_extend_the_wall_deadline,
    ),
    (
        "an_unenforced_deadline_launches_without_a_wall_bound",
        an_unenforced_deadline_launches_without_a_wall_bound,
    ),
    ("natural_exit_races_cancel", natural_exit_races_cancel),
    (
        "immediate_exit_identity_survives_absent_observation",
        immediate_exit_identity_survives_absent_observation,
    ),
    (
        "cleanup_retries_a_transient_census_failure",
        cleanup_retries_a_transient_census_failure,
    ),
];

fn settle_writers(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with("-writer"))
        {
            let clock = SystemClock::new();
            let _settled = Directory::open_anchor(&entry.path())?.lock(
                OsStr::new("writer.lock"),
                LockMode::Exclusive,
                budget(&clock)?,
                &CancelToken::new(),
                &clock,
            )?;
        }
    }
    Ok(())
}

fn run_case(name: &str) -> Result<()> {
    let case = CASES
        .iter()
        .find(|(label, _)| *label == name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown custody test"))?;
    let escape = matches!(
        name,
        "escapee_is_ended_beside_an_unprovable_nested_owner_without_repeated_failures"
            | "escapee_is_ended_with_no_child_registry_and_a_present_holder"
            | "detached_descendant_in_the_attempt_sandbox_is_found_and_ended"
    );
    for scoped in [false, true].into_iter().take(if escape { 2 } else { 1 }) {
        let root = provenant_os::fixture::short_tempdir("terminal-checkpoint.sock", |root| {
            tempfile::Builder::new().prefix("s").tempdir_in(root)
        })?;
        let cleanup = fixture::ProcessCleanupGuard::new(root.path());
        if scoped {
            let state = root.path().join("PROVENANT_STATE_DIR");
            std::fs::create_dir(&state)?;
            std::fs::write(state.join("s2-live-tree"), b"enabled")?;
        }
        (case.1)(root.path())?;
        settle_writers(root.path())?;
        cleanup.disarm();
    }
    Ok(())
}

/// The system clock, with wall time jumped forward once the marker appears,
/// as a sleeping host's would be.
struct JumpingClock {
    sleeping: PathBuf,
    jump: i64,
}
impl provenant_core::Clock for JumpingClock {
    fn wall_now(&self) -> std::result::Result<provenant_core::WallTime, provenant_core::TimeError> {
        let now = provenant_core::Clock::wall_now(&SystemClock::new())?;
        let offset = if self.sleeping.exists() { self.jump } else { 0 };
        provenant_core::WallTime::from_micros(now.as_micros() + offset * 1_000_000)
    }
    fn mono_now(&self) -> provenant_core::MonoTime {
        provenant_core::Clock::mono_now(&SystemClock::new())
    }
    fn host_monotonic_micros(&self) -> std::result::Result<u64, provenant_core::TimeError> {
        provenant_core::Clock::host_monotonic_micros(&SystemClock::new())
    }
    fn boot_identity(&self) -> std::result::Result<String, provenant_core::TimeError> {
        provenant_core::Clock::boot_identity(&SystemClock::new())
    }
    fn wait_until(
        &self,
        deadline: provenant_core::MonoTime,
    ) -> std::result::Result<(), provenant_core::TimeError> {
        provenant_core::Clock::wait_until(&SystemClock::new(), deadline)
    }
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.as_slice() == [OsString::from("--capture-idle-cpu")] {
        let root = provenant_os::fixture::short_tempdir("idle-census.sock", |root| {
            tempfile::Builder::new().prefix("cpu").tempdir_in(root)
        })?;
        let cleanup = fixture::ProcessCleanupGuard::new(root.path());
        idle_supervisor(root.path())?;
        settle_writers(root.path())?;
        cleanup.disarm();
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "internal")
        && args.get(1).is_some_and(|a| a == "supervise")
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        // The production shape wires no child registry. An unreadable registry
        // is wired explicitly to keep a blocker for retention tests; graph
        // children no longer withhold a lane's own signals (#3568).
        let production_shape = home.join(S2_PRODUCTION_SHAPE).is_file();
        let unreadable_registry = home.join(S2_UNREADABLE_CHILD_REGISTRY).is_file();
        let refusal_marker = home.join(S2_REFUSE_ADMISSION);
        let fast_census = home.join(S2_FAST_CENSUS).is_file();
        let jump_marker = home.join(S2_WALL_JUMP);
        let jump = std::fs::read_to_string(&jump_marker)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        // The jump starts once the test has the provider connected: a stop at
        // once would end it before it could.
        let sleeping = home.join(S2_WALL_JUMP_NOW);
        let jumping = JumpingClock {
            sleeping,
            jump: jump.unwrap_or(0),
        };
        let production_holder = ProductionHolder;
        let registry = FileChildRegistry { home };
        let observer = CensusGateObserver;
        let publisher = match std::env::var_os("PROVENANT_STATE_DIR") {
            Some(path) => fixture::ExitPublicationFaults::from_state_dir(&PathBuf::from(path))?,
            None => None,
        };
        let tracking_publisher = std::env::var_os("PROVENANT_STATE_DIR")
            .map(PathBuf::from)
            .filter(|state| state.join("s2-tracking-failure").is_file())
            .and_then(|state| {
                state
                    .parent()
                    .map(|root| TrackingPublisher(root.to_path_buf()))
            });
        let refusal = match std::fs::read(&refusal_marker) {
            Ok(marker) => Some(RefusingHolder {
                clock: marker == b"clock",
            }),
            Err(_) => None,
        };
        let supervised = provenant_supervisor::supervise(
            &args[2..],
            GuardianHooks {
                holder: refusal
                    .as_ref()
                    .map(|holder| holder as &dyn provenant_supervisor::Holder)
                    .or_else(|| {
                        production_shape
                            .then_some(&production_holder as &dyn provenant_supervisor::Holder)
                    }),
                children: (!production_shape || unreadable_registry)
                    .then_some(&registry as &dyn ChildRegistry),
                observer: Some(&observer),
                wall_clock: jump
                    .is_some()
                    .then_some(&jumping as &dyn provenant_core::Clock),
                census_cadence: fast_census.then_some(CensusCadence {
                    full_ms: 100,
                    watched_full_ms: 100,
                    tracking_ms: 20,
                }),
                exit_publisher: tracking_publisher
                    .as_ref()
                    .map(|item| item as &dyn ExitPublisher)
                    .or_else(|| publisher.as_ref().map(|item| item as &dyn ExitPublisher)),
                stdout_decoder: Some(&Decoder),
                ..Default::default()
            },
        );
        // Exit as `internal supervise` does: by the typed error's status.
        if let Err(error) = supervised {
            let _ = writeln!(io::stderr(), "supervise: {error}");
            std::process::exit(i32::from(error.outcome().0.exit_code()));
        }
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "--fixture")
        && args.get(1).is_some_and(|a| a == "s2-owner")
    {
        return owner_process(&std::env::current_dir()?);
    }
    if args.first().is_some_and(|a| a == "--fixture")
        && args.get(1).is_some_and(|a| a == "s2-owner-tree")
    {
        return owner_with_descendant(&std::env::current_dir()?);
    }
    if fixture::dispatch()? {
        return Ok(());
    }
    let names: Vec<_> = CASES
        .iter()
        .filter(|_| cfg!(target_os = "macos"))
        .map(|(name, _)| *name)
        .collect();
    fixture::run_libtest(&args, &names, |name| {
        run_case(name).map_err(|error| io::Error::other(error.to_string()))
    })?;
    Ok(())
}
