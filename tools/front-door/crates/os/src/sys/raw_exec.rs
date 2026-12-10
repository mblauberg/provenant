//! Direct-child utility custody; all descriptor flags and signals stay here.
use super::reaper::Permit;
use crate::exec::Termination;
use crate::identity::Signal;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};

#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum ProcessCensusState {
    Zombie,
    Live,
    Vanished,
    Unclassified,
}

#[cfg(target_os = "macos")]
fn classify_process(pid: i32) -> ProcessCensusState {
    // Public Darwin SDK: sys/sysctl.h kinfo_proc begins with kp_proc;
    // sys/proc.h extern_proc offsetof(p_flag) is 32, offsetof(p_stat) is 36,
    // offsetof(p_pid) is 40.
    #[repr(C)]
    struct KinfoProcStat {
        _prefix: [u8; 32],
        p_flag: libc::c_int,
        p_stat: libc::c_char,
        _pad: [u8; 3],
        p_pid: libc::pid_t,
        _opaque: [u8; 648 - 44],
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut record = std::mem::MaybeUninit::<KinfoProcStat>::zeroed();
    let mut size = std::mem::size_of_val(&record);
    // SAFETY: sysctl with KERN_PROC_PID writes a kinfo_proc struct into the
    // zeroed, suitably aligned record buffer. The 4-element MIB array is valid.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            record.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return ProcessCensusState::Vanished;
        }
        return ProcessCensusState::Unclassified;
    }
    // On macOS, sysctl returns status 0 with size 0 when the process does not exist.
    if size == 0 {
        return ProcessCensusState::Vanished;
    }
    if size < 44 {
        return ProcessCensusState::Unclassified;
    }
    // SAFETY: the zeroed record was written up to `size >= 44` bytes by the kernel.
    let record = unsafe { record.assume_init() };
    if record.p_pid != pid {
        return ProcessCensusState::Unclassified;
    }
    // sys/proc.h P_WEXIT: the process is exiting and XNU already excludes it
    // from group delivery, though p_stat has not reached SZOMB yet.
    const P_WEXIT: libc::c_int = 0x0000_2000;
    if record.p_stat == libc::SZOMB as libc::c_char || record.p_flag & P_WEXIT != 0 {
        ProcessCensusState::Zombie
    } else {
        ProcessCensusState::Live
    }
}

#[cfg(target_os = "macos")]
fn zombie_is_only_group_member(pid: u32) -> bool {
    // XNU excludes zombies from killpg and reports EPERM if none remain.
    // If a member is transitioning through exit or concurrent reap, retry boundedly.
    const MAX_ATTEMPTS: usize = 10;
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut members = [0_i32; 128];
        const PROC_PGRP_ONLY: u32 = 2;
        let buffer_size = std::mem::size_of_val(&members) as i32;
        // SAFETY: members is stack-allocated, aligned writable memory.
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_PGRP_ONLY,
                pid,
                members.as_mut_ptr().cast(),
                buffer_size,
            )
        };
        // Zero, denial, truncation (bytes >= buffer_size) or unaligned bytes preserve the error.
        if bytes <= 0
            || bytes >= buffer_size
            || !(bytes as usize).is_multiple_of(std::mem::size_of::<i32>())
        {
            continue;
        }
        let count = bytes as usize / std::mem::size_of::<i32>();
        let slice = &members[..count];
        if !slice.contains(&(pid as i32)) {
            continue;
        }

        let mut all_zombies = true;

        for &member in slice {
            if member <= 0 {
                all_zombies = false;
                break;
            }
            match classify_process(member) {
                // A member reaped between the group kill and this census is no
                // longer signalable either: only a live or unreadable member
                // keeps the EPERM a real delivery failure (#3380).
                ProcessCensusState::Zombie | ProcessCensusState::Vanished => {}
                ProcessCensusState::Live | ProcessCensusState::Unclassified => {
                    all_zombies = false;
                    break;
                }
            }
        }

        if all_zombies {
            return true;
        }
    }
    false
}

/// Whether a failed group kill found only zombie processes, so nothing is
/// left to signal. Only macOS reports this as EPERM rather than ESRCH.
fn group_kill_found_only_zombie(error: &io::Error, pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        error.raw_os_error() == Some(libc::EPERM) && zombie_is_only_group_member(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (error, pid);
        false
    }
}

/// The process edge must keep this policy fixed and never independently reap
/// owned children. A blocked SIGCHLD is safe: polling still consumes status.
pub fn verify_child_wait_policy() -> io::Result<()> {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: a null input only queries SIGCHLD. The output points to writable,
    // correctly aligned storage; libc retains no pointer and changes no action.
    // Concurrent queries are independent. The process owner must serialise any
    // disposition changes against child custody (documented at SystemExecutor).
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), action.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful sigaction initialises the complete output record.
    let action = unsafe { action.assume_init() };
    if action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "child custody requires SIGCHLD without SIG_IGN or SA_NOCLDWAIT",
        ));
    }
    Ok(())
}

pub struct OwnedPid {
    child: Option<Child>,
    permit: Option<Permit>,
    reaped: bool,
    process_group: bool,
    cleanup_process_group: bool,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}
pub struct SpawnSpec<'a> {
    pub argv: &'a [OsString],
    pub env: Option<&'a [(OsString, OsString)]>,
    pub cwd: &'a Path,
    pub input: bool,
    pub secret_input: Option<&'a crate::exec::SecretInput>,
    pub inherited_lease: Option<&'a crate::fs::LockGuard>,
    pub inherited_profile: Option<&'a dyn super::profile::LimitSource>,
    /// A second descriptor the child and its descendants keep open; the lane
    /// port block, so it lasts as long as the process tree does.
    pub inherited_ports: Option<&'a crate::fs::LockGuard>,
    pub process_group: bool,
    pub capture_stdout: bool,
    pub capture_stderr: bool,
}
pub(super) fn nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: fd is borrowed and live for both calls; flags belong to this
    // private pipe description. No pointer, ownership or shared state escapes.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the same live, private descriptor is borrowed; F_SETFL preserves
    // other flags and retains no pointer or ownership. Errors use thread errno.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
/// Observe an owned direct child without releasing its PID/PGID reservation.
/// The caller must retain the unreaped Child while using the result.
pub(super) fn child_exited(pid: u32) -> io::Result<bool> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: the caller owns this unreaped direct child and reserves its PID/PGID.
    // waitid borrows aligned output storage; WNOWAIT keeps that identity
    // reserved until the caller explicitly reaps it.
    let mut interrupted = 0;
    loop {
        // SAFETY: the owned child and writable siginfo storage above
        // remain live across retries; WNOWAIT retains its PID.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as _,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted || interrupted == 8 {
            return Err(error);
        }
        interrupted += 1;
    }
    // SAFETY: successful waitid initialises siginfo; zero PID means
    // that no exit is ready. Linux exposes this field through a union.
    let info = unsafe { info.assume_init() };
    #[cfg(target_os = "linux")]
    // SAFETY: waitid initialised this siginfo; si_pid reads its PID union.
    let seen_pid = unsafe { info.si_pid() };
    #[cfg(not(target_os = "linux"))]
    let seen_pid = info.si_pid;
    if seen_pid == 0 {
        return Ok(false);
    }
    if seen_pid != pid as i32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "waitid observed another child",
        ));
    }
    Ok(true)
}

impl OwnedPid {
    /// PID/PGID of the direct child while it is still owned and unreaped.
    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().map(std::process::Child::id)
    }

    pub fn spawn(permit: Permit, spec: SpawnSpec<'_>) -> io::Result<Self> {
        Self::spawn_with_watchdog(permit, spec, None, false, false)
    }
    pub(crate) fn spawn_with_watchdog(
        permit: Permit,
        spec: SpawnSpec<'_>,
        watchdog: Option<std::time::Duration>,
        inherit_stdout: bool,
        inherit_stderr: bool,
    ) -> io::Result<Self> {
        Self::spawn_with_setup_inner(
            permit,
            spec,
            watchdog,
            inherit_stdout,
            inherit_stderr,
            |result| {
                if let Some(pipe) = &result.stdin {
                    nonblocking(pipe)?;
                }
                if let Some(pipe) = &result.stdout {
                    nonblocking(pipe)?;
                }
                if let Some(pipe) = &result.stderr {
                    nonblocking(pipe)?;
                }
                Ok(())
            },
        )
    }
    pub fn spawn_with_setup(
        permit: Permit,
        spec: SpawnSpec<'_>,
        setup: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::spawn_with_setup_inner(permit, spec, None, false, false, setup)
    }
    fn spawn_with_setup_inner(
        permit: Permit,
        spec: SpawnSpec<'_>,
        watchdog: Option<std::time::Duration>,
        inherit_stdout: bool,
        inherit_stderr: bool,
        setup: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<Self> {
        crate::effects::spawned();
        let profile = spec
            .inherited_profile
            .map(|source| source.prepare(spec.argv))
            .transpose()?;
        let argv = profile.as_ref().map_or(spec.argv, |pipe| pipe.argv());
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(spec.cwd)
            .stdin(if spec.input {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if spec.capture_stdout {
                Stdio::piped()
            } else if inherit_stdout {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .stderr(if spec.capture_stderr {
                Stdio::piped()
            } else if inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        if let Some(env) = spec.env {
            command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        }
        let secret = spec
            .secret_input
            .map(super::child::SecretPipe::new)
            .transpose()?;
        let mut environment = spec
            .env
            .map(<[_]>::to_vec)
            .unwrap_or_else(|| std::env::vars_os().collect());
        let mut pass = Vec::new();
        for lease in [spec.inherited_lease, spec.inherited_ports]
            .into_iter()
            .flatten()
        {
            pass.push(lease.handoff_file().as_fd());
        }
        if let Some(profile) = &profile {
            pass.push(profile.fd());
        }
        if let (Some(pipe), Some(input)) = (&secret, spec.secret_input) {
            environment = pipe.environment(input, &environment);
            pass.push(pipe.fd());
        }
        super::child::configure_command_with_watchdog(
            &mut command,
            &pass,
            Some(&environment),
            spec.process_group,
            watchdog,
        )?;
        let child = command.spawn().map_err(|error| {
            if profile.is_some() {
                super::profile::failure(format!("confined exec failed: {error}"))
            } else {
                error
            }
        })?;
        drop(secret);
        let mut result = Self {
            child: Some(child),
            permit: Some(permit),
            reaped: false,
            process_group: spec.process_group,
            cleanup_process_group: false,
            stdin: None,
            stdout: None,
            stderr: None,
        };
        if let Some(profile) = profile
            && let Some(child) = result.child.as_mut()
            && let Err(error) = profile.finish(child)
        {
            result.kill_before_transfer();
            return Err(error);
        }
        if let Some(child) = result.child.as_mut() {
            result.stdin = child.stdin.take();
            result.stdout = child.stdout.take();
            result.stderr = child.stderr.take();
        }
        if let Err(error) = setup(&mut result) {
            result.kill_before_transfer();
            return Err(error);
        }
        Ok(result)
    }
    fn signal_target(&self, child: &Child) -> i32 {
        let pid = child.id() as i32;
        // The unreaped session leader reserves this PID and its private PGID.
        if self.process_group { -pid } else { pid }
    }
    fn kill_direct(&self) {
        if self.reaped {
            return;
        }
        let Some(child) = self.child.as_ref() else {
            return;
        };
        // SAFETY: the Child handle retains this unreaped PID, so it cannot be
        // reused while the signal is sent. The direct child was just spawned
        // by this executor. kill borrows no memory and reports through errno.
        if unsafe { libc::kill(self.signal_target(child), libc::SIGKILL) } == 0 {
            return;
        }
        // ESRCH means it has already exited; any other failure remains owned
        // by the reaper after transfer. Preserve the original operation error.
        let _kill_error = io::Error::last_os_error();
    }
    fn kill_before_transfer(&mut self) {
        self.kill_direct();
        self.transfer_to_reaper();
    }
    fn transfer_to_reaper(&mut self) {
        if self.reaped {
            self.child.take();
            self.permit.take();
            return;
        }
        if let (Some(child), Some(permit)) = (self.child.take(), self.permit.take()) {
            permit.transfer(child);
        }
    }
    pub fn fail_and_transfer(mut self) {
        self.kill_before_transfer();
    }
    #[cfg(test)]
    pub fn pid_for_test(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
    pub fn observe(&mut self) -> io::Result<Option<Termination>> {
        if self.cleanup_process_group && !self.reaped {
            let pid = self
                .child
                .as_ref()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?
                .id();
            if !child_exited(pid)? {
                return Ok(None);
            }
            // SAFETY: WNOWAIT still reserves this private group leader's PID.
            // Killing before reaping cannot target a recycled process group.
            if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } != 0 {
                let error = io::Error::last_os_error();
                let empty = group_kill_found_only_zombie(&error, pid);
                if error.raw_os_error() != Some(libc::ESRCH) && !empty {
                    return Err(error);
                }
            }
        }
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        child.try_wait().map(|status| {
            status.map(|status| {
                self.reaped = true;
                match status.code() {
                    Some(code) => Termination::Exit(i64::from(code)),
                    None => Termination::Signal(i64::from(status.signal().unwrap_or(0))),
                }
            })
        })
    }
    pub(crate) fn cleanup_process_group_on_exit(&mut self, enabled: bool) {
        debug_assert!(!enabled || self.process_group);
        self.cleanup_process_group = enabled;
    }
    pub(crate) fn signal(&mut self, signal: Signal) -> io::Result<bool> {
        if self.reaped {
            return Ok(false);
        }
        // Re-observe immediately before delivery: an observed exit wins.
        if self.observe()?.is_some() {
            return Ok(false);
        }
        let child = self
            .child
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let sig = match signal {
            Signal::Terminate => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: this unreaped direct child reserves its PID. No other handle
        // can wait it through this API; concurrent OS death leaves a zombie,
        // never a recycled PID. kill borrows no memory, errno is thread-local.
        if unsafe { libc::kill(self.signal_target(child), sig) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        // A leader that exited since observe() is a zombie: nothing to signal.
        let zombie_only = self.process_group && group_kill_found_only_zombie(&error, child.id());
        if error.raw_os_error() == Some(libc::ESRCH) || zombie_only {
            Ok(false)
        } else {
            Err(error)
        }
    }
    pub fn ready(
        &self,
        out: Option<&ChildStdout>,
        err: Option<&ChildStderr>,
        input: Option<&ChildStdin>,
    ) -> io::Result<bool> {
        let mut fds = Vec::with_capacity(3);
        for fd in out
            .map(AsRawFd::as_raw_fd)
            .into_iter()
            .chain(err.map(AsRawFd::as_raw_fd))
        {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(input) = input {
            fds.push(libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            });
        }
        // SAFETY: poll borrows a private writable array of live borrowed pipe
        // descriptors, with exact count. It transfers no ownership; timeout is
        // at most 5ms, EINTR is retried by the outer bounded loop.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 5) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(result > 0)
    }
}
impl Drop for OwnedPid {
    fn drop(&mut self) {
        if !self.reaped {
            if self.cleanup_process_group {
                self.kill_direct();
            }
            self.transfer_to_reaper();
        }
    }
}

#[cfg(test)]
pub fn reap_pid_for_test(pid: u32) -> io::Result<i32> {
    let mut status = 0;
    // SAFETY: callers pass the PID returned by this test process's own spawn;
    // the fixture pauses its reaper before intentionally taking the wait.
    let waited = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    if waited == pid as libc::pid_t {
        Ok(status)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
pub fn pid_is_absent_for_test(pid: u32) -> io::Result<bool> {
    // SAFETY: signal zero only checks the status of the just-reaped fixture
    // PID and sends no signal; no pointer or ownership crosses the call.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(true)
    } else {
        Err(error)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn group_kill_of_an_unreaped_zombie_leader_is_not_an_error() {
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        let pid = child.id();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: the output is writable siginfo storage. WNOWAIT leaves the
        // child unreaped, so its PID and private PGID stay reserved.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0);
        // SAFETY: the unreaped zombie reserves this PGID; kill borrows nothing.
        assert_eq!(unsafe { libc::kill(-(pid as i32), libc::SIGKILL) }, -1);
        let error = io::Error::last_os_error();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        assert!(group_kill_found_only_zombie(&error, pid));
        let other = io::Error::from_raw_os_error(libc::EACCES);
        assert!(!group_kill_found_only_zombie(&other, pid));
        child.wait().unwrap();
    }

    #[test]
    fn group_kill_of_multiple_unreaped_zombies_is_not_an_error() {
        let mut leader = Command::new("true").process_group(0).spawn().unwrap();
        let pgid = leader.id();
        let mut member = Command::new("true")
            .process_group(pgid as i32)
            .spawn()
            .unwrap();

        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: WNOWAIT leaves both children unreaped so both stay zombies in PGID.
        let waited_leader = unsafe {
            libc::waitid(
                libc::P_PID,
                pgid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited_leader, 0);
        // SAFETY: WNOWAIT leaves member unreaped in PGID; output is writable siginfo storage.
        let waited_member = unsafe {
            libc::waitid(
                libc::P_PID,
                member.id() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited_member, 0);

        // SAFETY: both unreaped zombies keep the PGID reserved; kill borrows nothing.
        assert_eq!(unsafe { libc::kill(-(pgid as i32), libc::SIGKILL) }, -1);
        let error = io::Error::last_os_error();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        assert!(group_kill_found_only_zombie(&error, pgid));

        let other = io::Error::from_raw_os_error(libc::EACCES);
        assert!(!group_kill_found_only_zombie(&other, pgid));

        leader.wait().unwrap();
        member.wait().unwrap();
    }

    #[test]
    fn group_kill_refuses_when_live_member_remains() {
        let mut leader = Command::new("true").process_group(0).spawn().unwrap();
        let pgid = leader.id();
        let mut live = Command::new("sleep")
            .arg("10")
            .process_group(pgid as i32)
            .spawn()
            .unwrap();

        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: waitid on leader leaves leader as a zombie while member is still running.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pgid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0);

        let eperm = io::Error::from_raw_os_error(libc::EPERM);
        assert!(!group_kill_found_only_zombie(&eperm, pgid));

        live.kill().unwrap();
        live.wait().unwrap();
        leader.wait().unwrap();
    }
}
