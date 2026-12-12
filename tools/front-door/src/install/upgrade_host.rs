//! Per-host upgrade execution and its operator-facing result.
use super::{ChildRunner, apps, command_failed, command_failure};
use provenant_records::{
    command_result::NextStep,
    warning::{PEER_UNREACHABLE, Warning},
};
use serde::Serialize;
use std::path::Path;

pub(super) fn is_unreachable_ssh_outcome(result: &provenant_os::exec::ExecOutcome) -> bool {
    if result.termination != provenant_os::exec::Termination::Exit(255)
        || result.timed_out
        || result.cancelled
        || result.drain_truncated
        || result.stdout.truncated
        || result.stderr.truncated
        || result.stdout.read_failed
        || result.stderr.read_failed
    {
        return false;
    }
    let stderr = String::from_utf8_lossy(&result.stderr.bytes);
    [
        "Connection refused",
        "Connection timed out",
        "Operation timed out",
        "No route to host",
        "Network is unreachable",
        "Could not resolve hostname",
        "Name or service not known",
        "nodename nor servname provided",
    ]
    .iter()
    .any(|reason| stderr.contains(reason))
}

/// What a host report attests to. Drives the status verb in the human view;
/// a typed signal keeps the renderer from matching on the host's name or prose.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HostPhase {
    Upgrade,
    Verify,
}

#[derive(Serialize)]
pub(super) struct HostUpgrade {
    pub(super) host: String,
    pub(super) success: bool,
    /// This peer could not be reached before its upgrade completed.
    #[serde(skip_serializing_if = "is_false")]
    pub(super) pending: bool,
    pub(super) output: String,
    #[serde(skip)]
    pub(super) phase: HostPhase,
    /// Installed app version, reported for the local host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) app: Option<apps::Status>,
}

pub(super) fn run_upgrade_host(
    runner: &ChildRunner,
    name: String,
    argv: &[std::ffi::OsString],
    input: Option<&[u8]>,
    timeout_seconds: u64,
) -> HostUpgrade {
    let (success, pending, output) =
        match runner.execute_outcome(argv, &runner.cwd, input, 1_048_576, timeout_seconds) {
            Ok(result) if !command_failed(&result) => (
                true,
                false,
                String::from_utf8_lossy(&result.stdout.bytes).into_owned(),
            ),
            Ok(result) => (
                false,
                name != "local" && is_unreachable_ssh_outcome(&result),
                command_failure(&result),
            ),
            Err(error) => (false, false, error),
        };
    HostUpgrade {
        host: name,
        success,
        pending,
        output,
        phase: HostPhase::Upgrade,
        app: None,
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// The exact source the fleet used, available until its last result is reported.
#[derive(Clone, Copy)]
pub(super) enum UpgradeSelection<'a> {
    Source(&'a Path),
    Release(&'a str),
}

impl UpgradeSelection<'_> {
    pub(super) fn unreachable_peer_warning(self, name: &str, yes: bool) -> Warning {
        let selection = match self {
            Self::Source(path) => path.to_str().map(|path| ["--from-source", path]),
            Self::Release(tag) => Some(["--tag", tag]),
        };
        let next = match selection {
            Some(selection) => {
                let mut argv = vec!["provenant", "upgrade", "--host", name];
                argv.extend(selection);
                if yes {
                    argv.push("--yes");
                }
                NextStep::from_args(&argv, "upgrade the peer when it is available")
            }
            None => NextStep::condition(
                "retry with the original --from-source path when the peer is available",
            ),
        };
        Warning::new(
            PEER_UNREACHABLE,
            format!("peer {name} is unreachable; its upgrade is pending"),
            provenant_records::warning::detected_source(PEER_UNREACHABLE),
        )
        .subject(name.to_owned())
        .next_step(next)
    }
}
