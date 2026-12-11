//! Dev-only fixtures: dispatch scenario arguments before the test suite.
use crate::census::ProcessObserver;
mod cpu;
pub use cpu::capture_guardian_cpu;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

/// Cadence allowance for a full census followed by durable tracking publication.
/// Native census acquisition is entry-bounded, not time-bounded. The allowance
/// spans the main loop's watched thirty-second backstop of a default cadence;
/// retained custody keeps the five-second cadence, so it never governs this.
pub fn census_publication_cadence() -> std::time::Duration {
    std::time::Duration::from_millis(
        crate::guardian::WATCHED_FULL_CENSUS_INTERVAL_MS + crate::guardian::TRACKING_INTERVAL_MS,
    )
}

/// Inject native boot observation for reboot recovery tests only.
pub fn after_reboot_with(
    recovery: crate::custody::Recovery,
    attempt: &provenant_os::fs::Directory,
    scope: provenant_records::custody::Scope,
    observer: &dyn ProcessObserver,
) -> crate::custody::Result<Option<crate::custody::RebootRecovery>> {
    recovery.after_reboot_with(attempt, scope, observer)
}

/// Inject boot observation when acquiring a previous-boot reservation.
pub fn acquire_reboot_recovery_with(
    directory: provenant_os::fs::Directory,
    attempt: &provenant_os::fs::Directory,
    scope: provenant_records::custody::Scope,
    budget: provenant_core::WaitBudget,
    cancel: &provenant_core::CancelToken,
    clock: &dyn provenant_core::Clock,
    observer: &dyn ProcessObserver,
) -> crate::custody::Result<crate::custody::Recovery> {
    crate::custody::acquire_reboot_recovery_with(
        directory, attempt, scope, budget, cancel, clock, observer,
    )
}

/// Recorded custodians and their dependents are terminated when the guard drops.
pub struct ProcessCleanupGuard {
    root: PathBuf,
    armed: bool,
}
impl ProcessCleanupGuard {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            armed: true,
        }
    }

    pub fn disarm(mut self) {
        self.armed = false;
    }
}
impl Drop for ProcessCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            kill_recorded_processes(&self.root);
        }
    }
}

// Failure cleanup has a real-time bound so a broken fixture cannot hang the suite.
#[allow(clippy::disallowed_methods)]
fn kill_recorded_processes(root: &Path) {
    let mut custodians = std::collections::BTreeSet::new();
    let mut dependents = std::collections::BTreeSet::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        collect_recorded_processes(root, &mut custodians, &mut dependents);
        for identity in &dependents {
            if process_identity_is_live(identity) {
                let _ = signal_recorded_process(identity, libc::SIGKILL);
            }
        }
        if dependents
            .iter()
            .all(|identity| !process_identity_is_live(identity))
            || std::time::Instant::now() >= deadline
        {
            break;
        }
        std::thread::park_timeout(std::time::Duration::from_millis(25));
    }
    collect_recorded_processes(root, &mut custodians, &mut dependents);
    for identity in custodians.iter().chain(dependents.iter()) {
        if process_identity_is_live(identity) {
            let _ = signal_recorded_process(identity, libc::SIGKILL);
        }
    }
    let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < reap_deadline
        && custodians
            .iter()
            .chain(dependents.iter())
            .any(process_identity_is_live)
    {
        std::thread::park_timeout(std::time::Duration::from_millis(10));
    }
}

fn collect_recorded_processes(
    directory: &Path,
    custodians: &mut std::collections::BTreeSet<crate::census::ProcessIdentity>,
    dependents: &mut std::collections::BTreeSet<crate::census::ProcessIdentity>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_recorded_processes(&path, custodians, dependents);
            continue;
        }
        if !matches!(
            entry.file_name().to_str(),
            Some("reservation.json" | "process.json" | "fixture-process.json")
        ) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if let Some(identity) = value.get("guardian").and_then(parse_identity) {
            custodians.insert(identity);
        }
        if let Some(identity) = value.get("provider").and_then(parse_identity) {
            dependents.insert(identity);
        }
        if let Some(descendants) = value
            .get("descendants")
            .and_then(serde_json::Value::as_array)
        {
            dependents.extend(descendants.iter().filter_map(parse_identity));
        }
    }
}

fn parse_identity(value: &serde_json::Value) -> Option<crate::census::ProcessIdentity> {
    serde_json::from_value(value.clone()).ok()
}

#[allow(clippy::disallowed_methods)]
pub fn signal_recorded_process(
    identity: &crate::census::ProcessIdentity,
    signal: i32,
) -> io::Result<()> {
    if !process_identity_is_live(identity) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "recorded process identity is absent",
        ));
    }
    let pid = i32::try_from(identity.pid).map_err(|_| io::ErrorKind::InvalidInput)?;
    let child = Command::new("/bin/kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .spawn()?;
    let mut child = ChildGuard::new(child);
    let status = child.wait()?;
    child.detach();
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "kill command rejected the recorded process",
        ))
    }
}

/// Observe the exit status collected by the guardian's owning reaper.
// The fixture waits for the real supervisor reaper to publish an exit.
#[allow(clippy::disallowed_methods)]
pub fn guardian_exit_status(
    pid: u32,
    timeout: std::time::Duration,
) -> io::Result<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = provenant_os::sys::reaper::take_exit_status(pid) {
            return Ok(status);
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        provenant_os::sys::wait_pause(std::time::Duration::from_millis(5));
    }
}

fn process_identity_is_live(identity: &crate::census::ProcessIdentity) -> bool {
    // End-to-end command fixtures launch the production guardian, while
    // lower-level custody fixtures explicitly inject the recorded boot.
    let observation = if identity.boot == "fixture-recorded-boot-v1" {
        RecordedBootObserver.observe(identity.pid)
    } else {
        crate::census::SystemProcessObserver.observe(identity.pid)
    };
    matches!(
        observation,
        crate::census::ProcessObservation::Present(fact) if fact.identity == *identity
    )
}

/// Test fixture wrapper that kills and waits for an owned child during unwind.
pub struct ChildGuard {
    child: Child,
    armed: bool,
}
impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self { child, armed: true }
    }

    /// Leave a deliberately detached fixture process alive after its setup succeeds.
    pub fn detach(&mut self) {
        self.armed = false;
    }
}
impl Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.child
    }
}
impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.armed && !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Minimal libtest command protocol for `harness = false` executables.
// This fixture process's stdout is the wire protocol its test parent reads.
#[allow(clippy::disallowed_methods)]
pub fn run_libtest(
    args: &[OsString],
    test_names: &[&str],
    mut run: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let mut list = false;
    let mut ignored = false;
    let mut exact = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].to_str() {
            Some("--list") => list = true,
            Some("--ignored") => ignored = true,
            Some("--exact") => {
                index += 1;
                exact = Some(
                    args.get(index)
                        .and_then(|arg| arg.to_str())
                        .ok_or(io::ErrorKind::InvalidInput)?,
                );
            }
            Some("--format") => {
                index += 1;
                if args.get(index).and_then(|arg| arg.to_str()) != Some("terse") {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
            }
            Some("--nocapture" | "--show-output" | "--quiet") => {}
            Some("--test-threads") => index += 1,
            Some(argument) if argument.starts_with("--test-threads=") => {}
            Some(argument) if argument.starts_with("--color=") => {}
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
        index += 1;
    }
    let selected: Vec<&str> = if let Some(name) = exact {
        if !test_names.contains(&name) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "unknown exact test name",
            ));
        }
        vec![name]
    } else {
        test_names.to_vec()
    };
    if ignored {
        return Ok(());
    }
    if list {
        let mut stdout = io::stdout().lock();
        for name in selected {
            stdout.write_all(format!("{name}: test\n").as_bytes())?;
        }
        return Ok(());
    }
    for name in selected {
        io::stdout()
            .lock()
            .write_all(format!("test {name} ... ").as_bytes())?;
        run(name)?;
        io::stdout().lock().write_all(b"ok\n")?;
    }
    Ok(())
}

pub fn config_environment() -> Vec<OsString> {
    [
        "HOME",
        "PROVENANT_STATE_DIR",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_NOSYSTEM",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "CURSOR_CONFIG_DIR",
        "AGY_HOME",
        "OPENCODE_CONFIG_DIR",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

pub fn environment(root: &Path) -> Vec<(OsString, OsString)> {
    let mut env = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
    ];
    for name in [
        "HOME",
        "PROVENANT_STATE_DIR",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "CURSOR_CONFIG_DIR",
        "AGY_HOME",
        "OPENCODE_CONFIG_DIR",
    ] {
        env.push((name.into(), root.join(name).into_os_string()));
    }
    env
}

pub fn argv(scenario: &str) -> io::Result<Vec<OsString>> {
    argv_with_args(scenario, &[])
}
pub fn argv_with_args(scenario: &str, extra: &[OsString]) -> io::Result<Vec<OsString>> {
    let mut argv = vec![
        std::env::current_exe()?.into_os_string(),
        "--fixture".into(),
        scenario.into(),
    ];
    argv.extend_from_slice(extra);
    Ok(argv)
}

pub fn command_with_args(
    scenario: &str,
    extra: &[OsString],
    root: &Path,
    new_session: bool,
) -> io::Result<Command> {
    let argv = argv_with_args(scenario, extra)?;
    let env = environment(root);
    provenant_os::sys::fixture_command(&argv, &env, root, new_session)
}
pub fn command(scenario: &str, root: &Path) -> io::Result<Command> {
    command_with_args(scenario, &[], root, false)
}

#[cfg(feature = "fixture")]
pub struct ReaperFixture {
    reaper: provenant_os::sys::reaper::Reaper,
}
#[cfg(feature = "fixture")]
impl ReaperFixture {
    pub fn new(capacity: usize) -> io::Result<Self> {
        Ok(Self {
            reaper: provenant_os::sys::reaper::Reaper::new_paused(capacity)?,
        })
    }
    /// Transfer a spawned fixture child into the paused reaper.
    pub fn transfer(&self, scenario: &str, extra: &[OsString], root: &Path) -> io::Result<()> {
        provenant_os::sys::raw_exec::verify_child_wait_policy()?;
        let permit = self
            .reaper
            .reserve()
            .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
        let argv = argv_with_args(scenario, extra)?;
        let env = environment(root);
        let child = provenant_os::sys::raw_exec::OwnedPid::spawn(
            permit,
            provenant_os::sys::raw_exec::SpawnSpec {
                argv: &argv,
                env: Some(&env),
                cwd: root,
                input: false,
                secret_input: None,
                inherited_lease: None,
                inherited_profile: None,
                inherited_ports: None,
                process_group: false,
                capture_stdout: false,
                capture_stderr: false,
            },
        )?;
        drop(child);
        Ok(())
    }
    pub fn occupied(&self) -> usize {
        self.reaper.occupied_fixture()
    }
    pub fn resume(&self) {
        self.reaper.resume();
    }
    pub fn wait_for_occupied(
        &self,
        maximum: usize,
        timeout: std::time::Duration,
    ) -> io::Result<usize> {
        self.reaper.wait_for_occupied(maximum, timeout)
    }
}
#[cfg(feature = "fixture")]
impl Drop for ReaperFixture {
    fn drop(&mut self) {
        self.reaper.resume();
    }
}

#[cfg(feature = "fixture")]
pub fn fixture_accept(
    listener: &std::os::unix::net::UnixListener,
    timeout: std::time::Duration,
) -> io::Result<std::os::unix::net::UnixStream> {
    provenant_os::sys::fixture_accept(listener, timeout)
}

#[cfg(feature = "fixture")]
pub fn fixture_read_byte(
    stream: &mut std::os::unix::net::UnixStream,
    timeout: std::time::Duration,
) -> io::Result<u8> {
    provenant_os::sys::fixture_read_byte(stream, timeout)
}

/// Temporary-root marker driven publisher faults for the guardian integration test.
/// The production path never constructs this type.
pub struct ExitPublicationFaults {
    state_dir: PathBuf,
}
pub const S2_EXIT_PUBLICATION_CONFIG: &str = "s2-exit-publication.config";
pub const S2_EXIT_PUBLICATION_ENOSPC_ONCE: &str = "s2-exit-publication.enospc-once";
pub const S2_EXIT_PUBLICATION_SYNC_BLOCKED: &str = "s2-exit-publication.sync-blocked";
pub const S2_EXIT_PUBLICATION_DURABLE: &str = "s2-exit-publication.durable";
pub const S2_PROCESS_CHECKPOINT_ENOSPC: &str = "s2-process-checkpoint.enospc";
pub const S2_PROCESS_CHECKPOINT_FAILED: &str = "s2-process-checkpoint.failed";
pub const S2_RESERVATION_SYNC_BLOCKED: &str = "s2-reservation-sync-blocked";
pub const S2_RESERVATION_SYNC_PENDING: &str = "s2-reservation-sync-pending";

impl ExitPublicationFaults {
    pub fn from_state_dir(state_dir: &Path) -> io::Result<Option<Self>> {
        match std::fs::read(state_dir.join(S2_EXIT_PUBLICATION_CONFIG)) {
            Ok(config) if config == b"enospc-post-link-sync-v1\n" => Ok(Some(Self {
                state_dir: state_dir.to_path_buf(),
            })),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown exit publication fixture config",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.state_dir.join(name)
    }
}
impl crate::ExitPublisher for ExitPublicationFaults {
    fn checkpoint(
        &self,
        directory: &provenant_os::fs::Directory,
        bytes: &[u8],
    ) -> crate::custody::Result<provenant_os::fs::Publication> {
        let fail = self.marker(S2_PROCESS_CHECKPOINT_ENOSPC);
        match marker_present(&fail) {
            Ok(true) => {
                std::fs::write(
                    self.marker(S2_PROCESS_CHECKPOINT_FAILED),
                    b"ENOSPC injected",
                )?;
                Err(injected_fs_error(
                    "fixture process checkpoint",
                    PathBuf::from("process.json"),
                    libc::ENOSPC,
                )
                .into())
            }
            Ok(false) => Ok(directory.atomic_write(
                std::ffi::OsStr::new("process.json"),
                ".process-",
                bytes,
                provenant_os::fs::PublishMode::Replace,
            )?),
            Err(source) => Err(provenant_os::fs::FsError::Io {
                operation: "read fixture checkpoint marker",
                path: fail,
                source,
            }
            .into()),
        }
    }

    fn publish(
        &self,
        directory: &provenant_os::fs::Directory,
        bytes: &[u8],
    ) -> crate::custody::Result<provenant_os::fs::Publication> {
        let once = self.marker(S2_EXIT_PUBLICATION_ENOSPC_ONCE);
        match std::fs::remove_file(&once) {
            Ok(()) => {
                return Err(injected_fs_error(
                    "fixture exit publication",
                    PathBuf::from("process-exit.json"),
                    libc::ENOSPC,
                )
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let blocked = self.marker(S2_EXIT_PUBLICATION_SYNC_BLOCKED);
        let publication = directory.atomic_write_with_faults(
            std::ffi::OsStr::new("process-exit.json"),
            ".exit-",
            bytes,
            provenant_os::fs::PublishMode::NoReplace,
            &mut DirectorySyncOperations {
                sync: |directory: &provenant_os::fs::Directory| match marker_present(&blocked) {
                    Ok(true) => Err(injected_fs_error(
                        "fixture post-link directory sync",
                        PathBuf::from("process-exit.json"),
                        libc::ENOSPC,
                    )),
                    Ok(false) => directory.sync(),
                    Err(source) => Err(provenant_os::fs::FsError::Io {
                        operation: "read fixture sync marker",
                        path: blocked.clone(),
                        source,
                    }),
                },
            },
        )?;
        Ok(publication)
    }

    fn commit_reservation(
        &self,
        directory: &provenant_os::fs::Directory,
        bytes: &[u8],
    ) -> crate::custody::Result<provenant_os::fs::Publication> {
        let blocked = self.marker(S2_RESERVATION_SYNC_BLOCKED);
        let pending = self.marker(S2_RESERVATION_SYNC_PENDING);
        let publication = directory.atomic_write_with_faults(
            std::ffi::OsStr::new("reservation.json"),
            ".reservation-",
            bytes,
            provenant_os::fs::PublishMode::Replace,
            &mut DirectorySyncOperations {
                sync: |directory: &provenant_os::fs::Directory| match marker_present(&blocked) {
                    Ok(true) => {
                        std::fs::write(&pending, b"reservation visible; directory sync blocked")
                            .map_err(|source| provenant_os::fs::FsError::Io {
                                operation: "write fixture reservation sync marker",
                                path: pending.clone(),
                                source,
                            })?;
                        Err(injected_fs_error(
                            "fixture post-link reservation directory sync",
                            PathBuf::from("reservation.json"),
                            libc::ENOSPC,
                        ))
                    }
                    Ok(false) => directory.sync(),
                    Err(source) => Err(provenant_os::fs::FsError::Io {
                        operation: "read fixture reservation sync marker",
                        path: blocked.clone(),
                        source,
                    }),
                },
            },
        )?;
        Ok(publication)
    }

    fn sync_visible(&self, directory: &provenant_os::fs::Directory) -> crate::custody::Result<()> {
        let blocked = self.marker(S2_EXIT_PUBLICATION_SYNC_BLOCKED);
        if marker_present(&blocked)? {
            return Err(injected_fs_error(
                "fixture visible exit sync",
                PathBuf::from("process-exit.json"),
                libc::ENOSPC,
            )
            .into());
        }
        directory.sync()?;
        std::fs::write(
            self.marker(S2_EXIT_PUBLICATION_DURABLE),
            b"directory sync completed",
        )?;
        Ok(())
    }
}
// The shared production seam remains AtomicWriteOperations; fixture-only
// directory-sync faults delegate every other storage operation unchanged.
struct DirectorySyncOperations<F> {
    sync: F,
}
impl<F: FnMut(&provenant_os::fs::Directory) -> provenant_os::fs::Result<()>>
    provenant_os::fs::AtomicWriteOperations for DirectorySyncOperations<F>
{
    fn write(
        &mut self,
        file: &mut provenant_os::fs::FileHandle,
        bytes: &[u8],
        path: &Path,
    ) -> provenant_os::fs::Result<()> {
        file.write_all(bytes)
            .map_err(|source| provenant_os::fs::FsError::Io {
                operation: "write fixture staging file",
                path: path.into(),
                source,
            })
    }
    fn sync_file(&mut self, file: &provenant_os::fs::FileHandle) -> provenant_os::fs::Result<()> {
        file.sync()
    }
    fn rename(
        &mut self,
        directory: &provenant_os::fs::Directory,
        temporary: &std::ffi::OsStr,
        name: &std::ffi::OsStr,
        mode: provenant_os::fs::PublishMode,
    ) -> provenant_os::fs::Result<()> {
        match mode {
            provenant_os::fs::PublishMode::NoReplace => {
                directory.rename_noreplace(temporary, directory, name)
            }
            provenant_os::fs::PublishMode::Replace => directory.replace(temporary, directory, name),
        }
    }
    fn sync_directory(
        &mut self,
        directory: &provenant_os::fs::Directory,
    ) -> provenant_os::fs::Result<()> {
        (self.sync)(directory)
    }
}

fn marker_present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
fn injected_fs_error(
    operation: &'static str,
    path: PathBuf,
    errno: i32,
) -> provenant_os::fs::FsError {
    provenant_os::fs::FsError::Io {
        operation,
        path,
        source: io::Error::from_raw_os_error(errno),
    }
}

// Fixture modes intentionally hold until their supervising test ends them.
#[allow(clippy::disallowed_methods)]
pub fn dispatch() -> io::Result<bool> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_none_or(|arg| arg != "--fixture") {
        return Ok(false);
    }
    let scenario = args
        .get(2)
        .and_then(|arg| arg.to_str())
        .ok_or(io::ErrorKind::InvalidInput)?;
    match scenario {
        "inheritance-parent" | "failed-replace" => {
            use std::os::fd::AsRawFd;
            let fd = provenant_os::sys::fixture_parent_state()?;
            let raw = fd.as_raw_fd();
            let root = std::env::current_dir()?;
            if scenario == "failed-replace" {
                let error = provenant_os::sys::replace_process(
                    &root.join("does-not-exist"),
                    &[],
                    &environment(&root),
                );
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
                provenant_os::sys::fixture_check_inherited_state(raw, true)?;
            } else {
                let mut child = ChildGuard::new(
                    command_with_args(
                        "inheritance-probe",
                        &[raw.to_string().into()],
                        &root,
                        false,
                    )?
                    .spawn()?,
                );
                if !child.wait()?.success() {
                    return Err(io::Error::other(
                        "child inherited parent descriptors or signals",
                    ));
                }
            }
        }
        "inheritance-probe" => {
            let fd = args
                .get(3)
                .and_then(|arg| arg.to_str())
                .and_then(|arg| arg.parse::<i32>().ok())
                .ok_or(io::ErrorKind::InvalidInput)?;
            provenant_os::sys::fixture_check_inherited_state(fd, false)?;
        }
        "echo" => {
            io::copy(&mut io::stdin().lock(), &mut io::stdout().lock())?;
            io::stderr().write_all(b"done\r\n")?;
        }
        "bytes" => {
            io::stdout().write_all(b"a\0b\xff\nterminal\n")?;
            io::stderr().write_all(b"err\r\n")?;
        }
        "flood" => {
            for _ in 0..32 {
                io::stdout().write_all(&[b'x'; 8192])?;
                io::stderr().write_all(&[b'e'; 8192])?;
            }
        }
        "blocked" => {
            provenant_os::sys::fixture_ignore_term()?;
            io::stdout().write_all(b"ready\n")?;
            let mut byte = [0];
            loop {
                if io::stdin().read(&mut byte)? == 0 {
                    std::thread::park();
                }
            }
        }
        "socket-blocked" => {
            provenant_os::sys::fixture_ignore_term()?;
            let path = fixture_path(&args, 3)?;
            let mut stream = std::os::unix::net::UnixStream::connect(&path)?;
            stream.write_all(b"R")?;
            wait_for_eof(&mut stream)?;
        }
        // A fake provider that reports usage while it runs: the same call twice
        // (it counts once), then a second call that passes a budget of 1000.
        "usage-blocked" => {
            let path = fixture_path(&args, 3)?;
            let mut stream = std::os::unix::net::UnixStream::connect(&path)?;
            stream.write_all(b"R")?;
            io::stdout().write_all(b"usage:1:600\nusage:1:600\nusage:2:600\n")?;
            io::stdout().flush()?;
            wait_for_eof(&mut stream)?;
        }
        "hold-stdout" => {
            let path = fixture_path(&args, 3)?;
            let mut stream = std::os::unix::net::UnixStream::connect(&path)?;
            stream.write_all(b"R")?;
            io::stdout().write_all(b"held\n")?;
            wait_for_eof(&mut stream)?;
            let mut done = std::os::unix::net::UnixStream::connect(path)?;
            done.write_all(b"D")?;
        }
        "exit-with-descendant" => {
            let socket = fixture_path(&args, 3)?.into_os_string();
            let exit_socket = fixture_path(&args, 4)?.into_os_string();
            let root = std::env::current_dir()?;
            let mut child =
                ChildGuard::new(command_with_args("hold-stdout", &[socket], &root, true)?.spawn()?);
            let mut exiting = std::os::unix::net::UnixStream::connect(exit_socket)?;
            exiting.write_all(b"E")?;
            child.detach();
        }
        "s2-setsid-descendant" => {
            provenant_os::sys::fixture_ignore_term()?;
            let mut ready = std::os::unix::net::UnixStream::connect(fixture_path(&args, 3)?)?;
            // Connect first: the lane profile that follows denies other lookups
            // and sockets, as the production profile does.
            #[cfg(target_os = "macos")]
            if let Ok(name) = fixture_path(&args, 4) {
                provenant_os::sys::fixture_enter_attempt_sandbox(&name.to_string_lossy())?;
            }
            ready.write_all(b"R")?;
            ready.write_all(std::process::id().to_string().as_bytes())?;
            ready.write_all(b"\n")?;
            wait_for_eof(&mut ready)?;
        }
        "writer-lock-provider" => {
            // Ordinary provider children inherit non-CLOEXEC descriptors. Do
            // not use the utility runner here: it deliberately sanitises fds.
            let mut descendant = ChildGuard::new(
                Command::new(std::env::current_exe()?)
                    .args([
                        OsString::from("--fixture"),
                        OsString::from("s2-setsid-descendant"),
                        fixture_path(&args, 3)?.into_os_string(),
                    ])
                    .spawn()?,
            );
            let mut gate = std::os::unix::net::UnixStream::connect(fixture_path(&args, 4)?)?;
            gate.write_all(b"R")?;
            wait_for_eof(&mut gate)?;
            descendant.detach();
        }
        "s2-setsid-provider" | "s2-group-provider" => {
            let ready_socket = fixture_path(&args, 3)?.into_os_string();
            let gate_socket = fixture_path(&args, 4)?;
            let root = std::env::current_dir()?;
            let mut descendant = ChildGuard::new(
                command_with_args(
                    "s2-setsid-descendant",
                    &[ready_socket],
                    &root,
                    scenario == "s2-setsid-provider",
                )?
                .spawn()?,
            );
            let mut gate = std::os::unix::net::UnixStream::connect(gate_socket)?;
            gate.write_all(b"R")?;
            wait_for_eof(&mut gate)?;
            descendant.detach();
        }
        "s2-short-parent-provider" => {
            let root = std::env::current_dir()?;
            if let Ok(path) = fixture_path(&args, 6) {
                let mut ready = std::os::unix::net::UnixStream::connect(path)?;
                ready.write_all(b"R")?;
                let mut command = [0_u8; 1];
                ready.read_exact(&mut command)?;
                if command != *b"S" {
                    return Err(io::Error::other("unexpected fixture command"));
                }
            }
            let extra = [
                fixture_path(&args, 3)?.into_os_string(),
                fixture_path(&args, 4)?.into_os_string(),
            ];
            let mut parent = ChildGuard::new(
                command_with_args("s2-short-parent", &extra, &root, false)?.spawn()?,
            );
            let mut gate = std::os::unix::net::UnixStream::connect(fixture_path(&args, 5)?)?;
            gate.write_all(b"R")?;
            wait_for_eof(&mut gate)?;
            parent.detach();
        }
        "s2-short-parent" => {
            let root = std::env::current_dir()?;
            let extra = [fixture_path(&args, 3)?.into_os_string()];
            let mut descendant = ChildGuard::new(
                command_with_args("s2-late-session", &extra, &root, false)?.spawn()?,
            );
            let mut gate = std::os::unix::net::UnixStream::connect(fixture_path(&args, 4)?)?;
            gate.write_all(b"R")?;
            writeln!(gate, "{}", std::process::id())?;
            wait_for_eof(&mut gate)?;
            descendant.detach();
        }
        "s2-late-session" => {
            let mut ready = std::os::unix::net::UnixStream::connect(fixture_path(&args, 3)?)?;
            ready.write_all(b"R")?;
            writeln!(ready, "{}", std::process::id())?;
            let mut command = [0_u8; 1];
            ready.read_exact(&mut command)?;
            if command != *b"S" {
                return Err(io::Error::other("unexpected fixture command"));
            }
            provenant_os::sys::fixture_create_session()?;
            ready.write_all(b"S")?;
            wait_for_eof(&mut ready)?;
        }
        "s2-detach-provider" | "s2-registered-detach-provider" => {
            if let Some(state) = std::env::var_os("PROVENANT_STATE_DIR").map(PathBuf::from)
                && state.join("s2-wait-for-reparent").is_file()
            {
                std::fs::write(
                    state.join("s2-detach-provider-pid.tmp"),
                    std::process::id().to_string(),
                )?;
                std::fs::rename(
                    state.join("s2-detach-provider-pid.tmp"),
                    state.join("s2-detach-provider-pid"),
                )?;
            }
            // Start a session-leading descendant, optionally in the attempt's
            // sandbox, then exit before a census follows the parent edge. The
            // registered variant also leaves a nested owner whose custody the
            // macOS census cannot prove, which forbids stops by descent.
            let warm_index = if scenario == "s2-detach-provider" {
                5
            } else {
                6
            };
            if let Ok(path) = fixture_path(&args, warm_index) {
                let mut warm = std::os::unix::net::UnixStream::connect(path)?;
                warm.write_all(b"R")?;
                let mut command = [0_u8; 1];
                warm.read_exact(&mut command)?;
                if command != *b"S" {
                    return Err(io::Error::other("unexpected fixture command"));
                }
            }
            let root = std::env::current_dir()?;
            let mut extra = vec![fixture_path(&args, 3)?.into_os_string()];
            if let Ok(profile) = fixture_path(&args, 4) {
                extra.push(profile.into_os_string());
            }
            let mut command = if extra.len() == 1 {
                // Ordinary detached services do not use our utility runner's
                // descriptor sweep. Preserve that behaviour in this fixture.
                let mut command = Command::new(std::env::current_exe()?);
                command
                    .args(["--fixture", "s2-setsid-descendant"])
                    .args(&extra);
                provenant_os::sys::fixture_session_on_exec(&mut command);
                command
            } else {
                command_with_args("s2-setsid-descendant", &extra, &root, true)?
            };
            ChildGuard::new(command.spawn()?).detach();
            if scenario == "s2-registered-detach-provider" {
                let owner = [fixture_path(&args, 5)?.into_os_string()];
                ChildGuard::new(
                    command_with_args("s2-registered-owner", &owner, &root, false)?.spawn()?,
                )
                .detach();
            }
        }
        "s2-registered-owner" => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or(io::ErrorKind::NotFound)?;
            let directory =
                provenant_os::fs::Directory::open_anchor(&home).map_err(io::Error::other)?;
            let clock = provenant_os::clock::SystemClock::new();
            let cancel = provenant_core::CancelToken::new();
            let lock = directory
                .lock(
                    std::ffi::OsStr::new("s2-owner.lock"),
                    provenant_os::fs::LockMode::Exclusive,
                    provenant_core::WaitBudget::cli(provenant_core::Clock::mono_now(&clock), 5)
                        .map_err(io::Error::other)?,
                    &cancel,
                    &clock,
                )
                .map_err(io::Error::other)?;
            let identity = match crate::census::ProcessObserver::observe(
                &RecordedBootObserver,
                i64::from(std::process::id()),
            ) {
                crate::census::ProcessObservation::Present(fact) => fact.identity,
                other => {
                    return Err(io::Error::other(format!(
                        "owner identity unavailable: {other:?}"
                    )));
                }
            };
            let bytes = serde_json::to_vec(&identity).map_err(io::Error::other)?;
            std::fs::write(home.join("s2-owner.json"), bytes)?;
            let mut ready = std::os::unix::net::UnixStream::connect(fixture_path(&args, 3)?)?;
            ready.write_all(b"R")?;
            wait_for_eof(&mut ready)?;
            drop(lock);
        }
        "s2-registered-provider" => {
            let ready_socket = fixture_path(&args, 3)?.into_os_string();
            let gate_socket = fixture_path(&args, 4)?;
            let root = std::env::current_dir()?;
            let mut owner = ChildGuard::new(
                command_with_args("s2-registered-owner", &[ready_socket], &root, false)?.spawn()?,
            );
            let mut gate = std::os::unix::net::UnixStream::connect(gate_socket)?;
            gate.write_all(b"R")?;
            wait_for_eof(&mut gate)?;
            owner.detach();
        }
        "s2-late-registered-provider" => {
            let ready_socket = fixture_path(&args, 3)?.into_os_string();
            let launch_gate = fixture_path(&args, 4)?;
            let hold_gate = fixture_path(&args, 5)?;
            let root = std::env::current_dir()?;
            let mut gate = std::os::unix::net::UnixStream::connect(launch_gate)?;
            gate.write_all(b"R")?;
            wait_for_eof(&mut gate)?;
            let mut owner = ChildGuard::new(
                command_with_args("s2-registered-owner", &[ready_socket], &root, false)?.spawn()?,
            );
            let mut gate = std::os::unix::net::UnixStream::connect(hold_gate)?;
            gate.write_all(b"R")?;
            wait_for_eof(&mut gate)?;
            owner.detach();
        }
        "wait-on-socket" => {
            let path = fixture_path(&args, 3)?;
            let mut stream = std::os::unix::net::UnixStream::connect(path)?;
            stream.write_all(b"R")?;
            wait_for_eof(&mut stream)?;
        }
        "terminal-stdin" => {
            io::stdout().write_all(b"terminal\n")?;
            let mut input = Vec::new();
            io::stdin().take(2 * 1024 * 1024).read_to_end(&mut input)?;
            io::stdout().write_all(b"EOF\n")?;
        }
        "terminal-blocked" => {
            io::stdout().write_all(b"terminal\n")?;
            let mut stream = std::os::unix::net::UnixStream::connect(fixture_path(&args, 3)?)?;
            stream.write_all(b"R")?;
            wait_for_eof(&mut stream)?;
        }
        "crash-guardian-provider" => {
            let identity = match RecordedBootObserver.observe(i64::from(std::process::id())) {
                crate::census::ProcessObservation::Present(fact) => fact.identity,
                _ => return Err(io::Error::other("fixture identity unavailable")),
            };
            std::fs::write(
                std::env::current_dir()?.join("fixture-process.json"),
                serde_json::to_vec(&serde_json::json!({"provider":identity}))?,
            )?;
            let mut stream = std::os::unix::net::UnixStream::connect(fixture_path(&args, 3)?)?;
            stream.write_all(b"R")?;
            writeln!(stream, "{}", std::process::id())?;
            // The guardian decodes this frame as an immediate exit. When the
            // caller supplies a reservation path, hold the frame until that
            // writer reservation records a complete census, so the crash
            // proves guardian loss only after that precondition holds. A
            // caller with only a socket keeps the original immediate crash.
            if let Ok(reservation) = fixture_path(&args, 4) {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let complete = std::fs::read(&reservation)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                        .and_then(|value| value.get("census_incomplete").and_then(|v| v.as_bool()))
                        == Some(false);
                    if complete {
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::other(
                            "guardian did not publish a complete census before the crash frame",
                        ));
                    }
                    std::thread::park_timeout(std::time::Duration::from_millis(5));
                }
            }
            io::stdout().write_all(b"crash-guardian\n")?;
            wait_for_eof(&mut stream)?;
        }
        "exit" => {}
        "marker" => std::fs::write(fixture_path(&args, 3)?, b"spawned")?,
        "wait-policy-ignore"
        | "wait-policy-no-wait"
        | "wait-policy-handler"
        | "wait-policy-blocked" => {
            provenant_os::sys::fixture_wait_policy(scenario)?;
            let marker = fixture_path(&args, 3)?;
            let argv = argv_with_args("marker", &[marker.into_os_string()])?;
            let root = std::env::current_dir()?;
            let env = environment(&root);
            let executor = provenant_os::exec::SystemExecutor::new(1).map_err(io::Error::other)?;
            let mut options = provenant_os::exec::ExecOptions::new(
                &argv,
                &root,
                std::time::Duration::from_secs(2),
            );
            options.env = Some(&env);
            use provenant_os::exec::Executor;
            match executor.execute(options) {
                Err(provenant_os::exec::ExecError::ChildWaitPolicy(_))
                    if matches!(scenario, "wait-policy-ignore" | "wait-policy-no-wait") => {}
                Ok(outcome)
                    if matches!(scenario, "wait-policy-blocked" | "wait-policy-handler")
                        && outcome.termination == provenant_os::exec::Termination::Exit(0) => {}
                _ => return Err(io::Error::other("unexpected child-wait policy result")),
            }
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    }
    Ok(true)
}
fn fixture_path(args: &[OsString], index: usize) -> io::Result<PathBuf> {
    args.get(index)
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
}
fn wait_for_eof(stream: &mut std::os::unix::net::UnixStream) -> io::Result<()> {
    let mut byte = [0; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(io::Error::from(io::ErrorKind::InvalidData)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Recorded boot key with live native process facts, injected explicitly.
pub struct RecordedBootObserver;
impl crate::census::ProcessObserver for RecordedBootObserver {
    fn boot_identity(&self) -> Result<String, crate::census::CensusError> {
        Ok("fixture-recorded-boot-v1".into())
    }
    fn observe(&self, pid: i64) -> crate::census::ProcessObservation {
        match crate::process_os::census::NativeProcessObserver::for_boot("fixture-recorded-boot-v1")
        {
            Ok(observer) => observer.observe(pid),
            Err(_) => crate::census::ProcessObservation::Unknown(
                crate::census::ObservationIssue::Malformed,
            ),
        }
    }
    fn observe_topology(&self, pid: i64) -> crate::census::ProcessObservation {
        match crate::process_os::census::NativeProcessObserver::for_boot("fixture-recorded-boot-v1")
        {
            Ok(observer) => observer.observe_topology(pid),
            Err(_) => crate::census::ProcessObservation::Unknown(
                crate::census::ObservationIssue::Malformed,
            ),
        }
    }
    fn census(&self, limit: usize) -> Result<crate::census::Census, crate::census::CensusError> {
        crate::process_os::census::NativeProcessObserver::for_boot("fixture-recorded-boot-v1")?
            .census(limit)
    }
    #[cfg(target_os = "macos")]
    fn live_census(
        &self,
        root: &crate::census::ProcessIdentity,
        known: &[crate::census::ProcessIdentity],
        limit: usize,
    ) -> Result<Option<crate::census::Census>, crate::census::CensusError> {
        crate::process_os::live_census::observe(self, root, known, limit)
    }
}

/// Fixture-only injection at the boot observation seam.
pub fn acquire_writer(
    directory: provenant_os::fs::Directory,
    scope: provenant_records::custody::Scope,
    budget: provenant_core::WaitBudget,
    cancel: &provenant_core::CancelToken,
    clock: &dyn provenant_core::Clock,
) -> crate::custody::Result<crate::custody::CustodyLease> {
    let binding = crate::custody::WriterBinding::from_verified(
        &directory,
        &directory,
        "refs/heads/fixture",
        provenant_core::GitOid::Sha1([0; 20]),
    )?;
    crate::custody::acquire_writer_with_observer(
        directory,
        scope,
        binding,
        budget,
        cancel,
        clock,
        &RecordedBootObserver,
    )
}

/// Fixture-only writer acquisition with a caller-created, verified binding.
/// This keeps tests on the real reservation and recovery path while injecting
/// only the recorded boot identity needed in sandboxed environments.
#[doc(hidden)]
pub fn acquire_writer_with_binding(
    directory: provenant_os::fs::Directory,
    scope: provenant_records::custody::Scope,
    binding: crate::custody::WriterBinding,
    budget: provenant_core::WaitBudget,
    cancel: &provenant_core::CancelToken,
    clock: &dyn provenant_core::Clock,
) -> crate::custody::Result<crate::custody::CustodyLease> {
    crate::custody::acquire_writer_with_observer(
        directory,
        scope,
        binding,
        budget,
        cancel,
        clock,
        &RecordedBootObserver,
    )
}

pub fn recovery_observation(recovery: &crate::custody::Recovery) -> crate::custody::RecoveryState {
    recovery.observe_with(&RecordedBootObserver)
}
/// Bind an unlaunched fixture reservation to its owned attempt directory.
pub fn bind_writer_attempt(
    mut lease: crate::custody::CustodyLease,
    attempt: &provenant_os::fs::Directory,
) -> crate::custody::Result<crate::custody::CustodyLease> {
    let metadata = attempt.metadata()?;
    lease.reservation.attempt_device = Some(metadata.device);
    lease.reservation.attempt_inode = Some(metadata.inode);
    lease.reservation.launch_state = crate::custody::LaunchState::NeverSpawned;
    lease.reservation.unresolved_cleanup = false;
    lease.reservation.census_incomplete = false;
    crate::custody::write_record(
        &lease.directory,
        "reservation.json",
        &lease.reservation,
        provenant_os::fs::PublishMode::Replace,
    )?
    .require_durable()?;
    Ok(lease)
}

/// Fixture-only spawned-state publication through the typed custody owner.
/// This models the guardian's durable reservation update without writing
/// reservation records directly from a higher-level crate's test.
#[doc(hidden)]
pub fn record_spawned_provider(
    lease: &mut crate::custody::CustodyLease,
    attempt: &provenant_os::fs::Directory,
    guardian: crate::census::ProcessIdentity,
    provider: crate::census::ProcessIdentity,
) -> crate::custody::Result<()> {
    lease.record_fixture_spawned_provider(attempt, guardian, provider)
}

/// Run once after a contended writer attempt releases the short observer gate.
/// This fixture seam synchronises observation tests without scheduler sleeps.
pub fn on_writer_lock_wait(hook: impl FnOnce() + 'static) {
    crate::custody::WRITER_LOCK_WAIT_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
mod libtest_tests {
    use super::*;

    #[test]
    fn unknown_exact_name_fails_in_every_mode() {
        for flags in [
            &[][..],
            &["--ignored"][..],
            &["--list"][..],
            &["--ignored", "--list"][..],
        ] {
            let args: Vec<OsString> = flags
                .iter()
                .copied()
                .chain(["--exact", "unknown"])
                .map(OsString::from)
                .collect();
            let error = run_libtest(&args, &["known"], |_| panic!("unknown test ran")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
        }
    }
}
