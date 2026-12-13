//! The `upgrade` command: release resolution, fleet execution and its report.
use super::report::{first_error_line, is_envelope, smoke_verdict};
use super::upgrade_host::{HostPhase, HostUpgrade, UpgradeSelection, run_upgrade_host};
use super::{
    ChildRunner, edge_error, install_error, last_upgrade_step, preview_smoke, read_install_receipt,
    run_verify_only, runner_for_verify, selected_targets, verify_installed_smoke,
};
use crate::{apps, emit, fail};
use provenant_cli as cli;
use provenant_os::clock::SystemClock;
use provenant_records::{CommandError, CommandResult, Outcome, warning::warn};
use std::path::PathBuf;

/// Refusal detail: name every failing host once with its bounded one-line
/// reason. The full per-host view lives in `--verify --json`; it must never
/// enter `error.message`, where a large capture could be paged away by the
/// renderer.
pub(super) fn failed_hosts_message(hosts: &[HostUpgrade]) -> String {
    let failed = hosts
        .iter()
        .filter(|host| !host.success && !host.pending)
        .count();
    let mut message = format!("{failed} host(s) failed:\n");
    for host in hosts.iter().filter(|host| !host.success && !host.pending) {
        message.push_str(&format!(
            "{}: {}\n",
            host.host,
            first_error_line(&host.output)
        ));
    }
    message
}

/// The `UPGRADE_FAILED` refusal. The renderer drops human output when an error
/// is set, so the next step points at the typed per-host detail in `--json`,
/// not at `--full`.
pub(super) fn failed_upgrade_result(hosts: Vec<HostUpgrade>) -> CommandResult<serde_json::Value> {
    let message = failed_hosts_message(&hosts);
    let mut result = CommandResult::new(
        "upgrade",
        Outcome::Error,
        serde_json::json!({"hosts": hosts}),
    );
    result.error = Some(CommandError::new(
        "UPGRADE_FAILED",
        message,
        None,
        vec![provenant_records::command_result::NextStep::condition(
            "run `provenant upgrade --verify --json` for the full per-host detail, resolve the failing host, then rerun `provenant upgrade`",
        )],
    ));
    result
}

/// Compact detail for one host: capability notices become a count, smoke
/// envelopes become a verdict, and no other line is a raw JSON envelope.
pub(super) fn compact_host_detail(host: &HostUpgrade) -> String {
    if host.phase == HostPhase::Verify {
        return smoke_verdict(&host.output);
    }
    let mut notices = 0usize;
    let mut detail = String::new();
    for line in host.output.lines() {
        if line.contains(provenant_config::NATIVE_CAPABILITY_UNAVAILABLE) {
            notices += 1;
        } else if line.trim_start().starts_with("step: ") {
            // Phase markers exist to name a timeout; the timeout line already does.
            continue;
        } else if !is_envelope(line) {
            detail.push_str(line);
            detail.push('\n');
        }
    }
    if notices > 0 {
        detail.push_str(&format!(
            "  {notices} native capability notice{}; use --full for detail\n",
            if notices == 1 { "" } else { "s" }
        ));
    }
    detail
}

/// One leading status line per host, followed by compact detail. `--full`
/// keeps every captured line instead.
pub(super) fn render_upgrade_hosts(hosts: &[HostUpgrade], full: bool) -> String {
    let mut human = String::new();
    for host in hosts {
        let status = match (host.success, host.phase) {
            (true, HostPhase::Verify) => "verified".to_owned(),
            _ if host.pending => format!("pending - {}", first_error_line(&host.output)),
            (true, HostPhase::Upgrade) => "upgraded".to_owned(),
            (false, _) => format!("failed - {}", first_error_line(&host.output)),
        };
        human.push_str(&format!("{}: {}\n", host.host, status));
        if full {
            human.push_str(&host.output);
            if !host.output.ends_with('\n') {
                human.push('\n');
            }
        } else {
            human.push_str(&compact_host_detail(host));
        }
        if let Some(app) = &host.app {
            human.push_str(&format!(
                "  app: {} ({})\n",
                app.path,
                app.version.as_deref().unwrap_or("version unknown")
            ));
            if app.warning.is_some() {
                human.push_str(&format!("  {}\n", apps::advisory(app)));
            }
        }
    }
    human
}

/// The `sh -c` payload sent to the local host and every Fabric peer. The tag is
/// resolved once by the caller so all hosts fetch the same release; the embedded
/// script owns the bounded resume/retry download and verifies it before unpacking.
pub(super) fn remote_upgrade_script(tag: &str) -> String {
    format!(
        "release_tag='{tag}'\n{}",
        include_str!("../upgrade-release.sh")
    )
}

/// Hosts selected by `--host` for an upgrade. `None` means every registered
/// peer; smoke placement is the separate `--verify-host` flag in `args.host`.
pub(super) fn selected_upgrade_hosts(
    args: &cli::Upgrade,
) -> Option<std::collections::BTreeSet<String>> {
    if args.common.host.is_empty()
        || args
            .common
            .host
            .iter()
            .any(|host| matches!(host, cli::HostArg::All))
    {
        None
    } else {
        Some(
            args.common
                .host
                .iter()
                .filter_map(|host| match host {
                    cli::HostArg::Named(name) => Some(name.clone()),
                    cli::HostArg::All => None,
                })
                .collect(),
        )
    }
}

pub(super) fn remaining_timeout_seconds(deadline: provenant_core::Deadline, maximum: u64) -> u64 {
    crate::smoke::remaining_seconds(&SystemClock::new(), deadline).min(maximum)
}

const LATEST_RELEASE_URL: &str = "https://github.com/mblauberg/provenant/releases/latest";
const LATEST_RELEASE_API: &str = "https://api.github.com/repos/mblauberg/provenant/releases/latest";

/// The tag named by the `releases/latest` redirect's effective URL.
pub(super) fn release_tag_from_latest_url(url: &str) -> Option<String> {
    let rest = url.split("/releases/tag/").nth(1)?;
    let tag = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .trim_end_matches('/');
    cli::install::release_tag(tag).ok()
}

/// A header from a raw HTTP header block, matched case-insensitively.
pub(super) fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// One refusal for an exhausted GitHub API allowance, naming the reset time so
/// the operator knows when a retry can succeed.
pub(super) fn rate_limit_message(reset: Option<&str>) -> String {
    let reset = reset
        .and_then(|value| value.trim().parse::<i64>().ok())
        .and_then(|epoch| jiff::Timestamp::from_second(epoch).ok())
        .map_or_else(
            || " Retry after the reset window.".to_owned(),
            |at| {
                format!(
                    " The limit resets at {at} (Unix timestamp {}).",
                    at.as_second()
                )
            },
        );
    format!(
        "GitHub API rate limit exceeded (HTTP 403).{reset} Set GITHUB_TOKEN, run `gh auth login`, or retry once the releases/latest redirect is reachable."
    )
}

/// Interpret the JSON release API reply. `headers` and `body` are the raw
/// response; `status` is its HTTP status.
pub(super) fn parse_release_api_reply(
    status: u16,
    headers: &str,
    body: &str,
) -> Result<String, String> {
    let rate_limited = status == 403
        && (header_value(headers, "x-ratelimit-remaining") == Some("0")
            || body.to_ascii_lowercase().contains("rate limit"));
    if rate_limited {
        return Err(rate_limit_message(header_value(
            headers,
            "x-ratelimit-reset",
        )));
    }
    if !(200..300).contains(&status) {
        let message = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| value["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| body.trim().to_owned());
        return Err(format!(
            "GitHub release API returned HTTP {status}: {message}"
        ));
    }
    let release: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| format!("GitHub release API returned invalid JSON: {error}"))?;
    release["tag_name"]
        .as_str()
        .and_then(|tag| cli::install::release_tag(tag).ok())
        .ok_or_else(|| "Latest release has no valid tag".to_owned())
}

/// Resolve the latest release from the github.com redirect, which spends no API
/// quota. Only a failed redirect falls back to the JSON API, and then with a
/// token when one exists.
pub(super) fn latest_release_tag(runner: &ChildRunner, seconds: u64) -> Result<String, String> {
    let redirect = runner
        .execute(
            &[
                "curl".into(),
                "-fLsS".into(),
                "--proto".into(),
                "=https".into(),
                "-o".into(),
                "/dev/null".into(),
                "-w".into(),
                "%{url_effective}".into(),
                LATEST_RELEASE_URL.into(),
            ],
            None,
            65_536,
            seconds,
        )
        .and_then(|output| {
            let url = String::from_utf8_lossy(&output).trim().to_owned();
            release_tag_from_latest_url(&url).ok_or_else(|| {
                format!("releases/latest redirect did not name a release tag: {url}")
            })
        });
    match redirect {
        Ok(tag) => Ok(tag),
        Err(redirect_error) => {
            let mut argv: Vec<std::ffi::OsString> = vec![
                "curl".into(),
                "-sS".into(),
                "--proto".into(),
                "=https".into(),
                "-D".into(),
                "/dev/stderr".into(),
                "-w".into(),
                "\n%{http_code}".into(),
            ];
            if let Some(token) = github_token(runner, seconds) {
                argv.extend([
                    "-H".into(),
                    format!("Authorization: Bearer {token}").into(),
                    "-H".into(),
                    "Accept: application/vnd.github+json".into(),
                ]);
            }
            argv.push(LATEST_RELEASE_API.into());
            let outcome = runner
                .execute_outcome(&argv, &runner.cwd, None, 1_048_576, seconds)
                .map_err(|error| {
                    format!("{error}; the releases/latest redirect also failed: {redirect_error}")
                })?;
            let stdout = String::from_utf8_lossy(&outcome.stdout.bytes);
            let stderr = String::from_utf8_lossy(&outcome.stderr.bytes);
            let (body, status) = stdout
                .rsplit_once('\n')
                .ok_or_else(|| format!("GitHub release API returned no HTTP status: {stderr}"))?;
            let status = status.trim().parse::<u16>().map_err(|_| {
                format!(
                    "GitHub release API returned an invalid HTTP status: {}",
                    status.trim()
                )
            })?;
            parse_release_api_reply(status, &stderr, body).map_err(|error| {
                format!("{error} (the releases/latest redirect also failed: {redirect_error})")
            })
        }
    }
}

/// A token for the release API: the environment's, else `gh auth token`.
pub(super) fn github_token(runner: &ChildRunner, seconds: u64) -> Option<String> {
    for key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Some(value) = std::env::var_os(key) {
            let value = value.to_string_lossy().trim().to_owned();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    let output = runner
        .execute(
            &["gh".into(), "auth".into(), "token".into()],
            None,
            4_096,
            seconds,
        )
        .ok()?;
    let token = String::from_utf8_lossy(&output).trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// A timeout that lands after the CLI cut-over is a stalled app refresh, not a
/// failed host. The receipt changing, or the last named step being an app step,
/// proves the CLI install committed.
pub(super) fn timed_out_after_cli_install(host: &HostUpgrade, receipt_changed: bool) -> bool {
    host.host == "local"
        && host.timed_out
        && !host.success
        && !host.pending
        && (receipt_changed
            || last_upgrade_step(&host.output).is_some_and(|step| step.starts_with("app")))
}

pub(crate) fn run_upgrade(
    args: cli::Upgrade,
    globals: &cli::Globals,
    timeout: Option<std::time::Duration>,
) -> u8 {
    let deadline = crate::smoke::deadline_after(
        &SystemClock::new(),
        timeout.unwrap_or(std::time::Duration::from_secs(1_200)),
    );
    let (environment, targets) = match selected_targets(globals, &[]) {
        Ok(value) => value,
        Err(error) => return edge_error("upgrade", error, globals),
    };
    if args.verify_only {
        return run_verify_only(
            &targets,
            &args,
            globals,
            remaining_timeout_seconds(deadline, 3_700),
        );
    }
    if args.dry_run {
        let runner = match runner_for_verify(&targets) {
            Ok(runner) => runner,
            Err(error) => {
                return fail(
                    "upgrade",
                    Outcome::Error,
                    "UPGRADE_VERIFY",
                    &error,
                    provenant_records::command_result::NextStep::condition(
                        "configure a valid verify runner, then rerun `provenant upgrade --dry-run`",
                    ),
                    globals,
                );
            }
        };
        let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("provenant"));
        let output = preview_smoke(
            &runner,
            &program,
            targets.roots.state.as_path(),
            &targets.home,
            &args,
            remaining_timeout_seconds(deadline, 60),
        );
        return match output {
            Ok(bytes) => {
                let human = format!(
                    "Smoke graph nodes from the running binary (not launched):\n{}",
                    String::from_utf8_lossy(&bytes)
                );
                emit(
                    &CommandResult::new(
                        "upgrade",
                        Outcome::Ok,
                        serde_json::json!({"verify": "dry_run", "preview": String::from_utf8_lossy(&bytes)}),
                    ),
                    globals,
                    &human,
                    false,
                )
            }
            Err(error) => fail(
                "upgrade",
                Outcome::Error,
                "UPGRADE_VERIFY",
                &error,
                provenant_records::command_result::NextStep::condition(
                    "fix the reported smoke preview failure, then rerun `provenant upgrade --dry-run`",
                ),
                globals,
            ),
        };
    }
    let receipt_before = match read_install_receipt(&targets) {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            return fail(
                "upgrade",
                Outcome::Invalid,
                "UPGRADE_RECEIPT",
                "No install receipt; run install first",
                provenant_records::command_result::NextStep::condition(
                    "run `provenant install` first, then rerun `provenant upgrade`",
                ),
                globals,
            );
        }
        Err(error) => return install_error("upgrade", &error, globals),
    };
    // The release tag or source manifest version is the version being installed.
    // Keep it so the final report can compare the app with the CLI that was just
    // installed, not with the version of the running binary.
    let mut upgrade_version: Option<String> = None;
    let mut version_warning: Option<String> = None;
    let upgraded = (|| -> Result<Vec<HostUpgrade>, String> {
        let config = provenant_cli::config_reads::read_for(&targets.roots, "install")
            .map_err(|error| error.to_string())?;
        let fabric = config.domains.fabric;
        let mut environment: Vec<_> = std::env::vars_os().collect();
        // The Rust report owns the app line; keep install.sh from printing it twice.
        environment.push(("PROVENANT_UPGRADE_QUIET_APP".into(), "true".into()));
        let runner = ChildRunner {
            executor: provenant_os::exec::SystemExecutor::new(1)
                .map_err(|error| error.to_string())?,
            environment,
            cwd: targets.home.clone(),
        };
        // Resolve latest once so every host downloads the same tag, even during a release.
        let mut install_args: Vec<std::ffi::OsString> =
            vec!["--upgrade".into(), "--non-interactive".into()];
        if args.yes {
            install_args.push("--yes".into());
        }
        let mut source_archive = None;
        let script;
        let tag;
        let selection;
        if let Some(source) = &args.from_source {
            script = std::fs::read(source.join("install.sh")).map_err(|error| error.to_string())?;
            let manifest = source.join("tools/front-door/Cargo.toml");
            upgrade_version = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
                .and_then(|document| {
                    document
                        .get("package")
                        .and_then(|package| package.get("version"))
                        .and_then(|version| version.as_str())
                        .map(str::to_owned)
                });
            if upgrade_version.is_none() {
                version_warning = Some(format!(
                    "could not read the installed CLI version from {}; the app comparison was skipped",
                    manifest.display()
                ));
            }
            selection = UpgradeSelection::Source(source);
            install_args.extend(["--source".into(), source.as_os_str().to_owned()]);
            if !fabric.peers.is_empty() {
                let files = runner.execute(
                    &[
                        provenant_os::git::git_executable()
                            .ok_or("Git unavailable")?
                            .into_os_string(),
                        "-C".into(),
                        source.as_os_str().to_owned(),
                        "ls-files".into(),
                        "-z".into(),
                    ],
                    None,
                    4_194_304,
                    remaining_timeout_seconds(deadline, 30),
                )?;
                source_archive = Some(runner.execute(
                    &[
                        "/usr/bin/tar".into(),
                        "-czf".into(),
                        "-".into(),
                        "-C".into(),
                        source.as_os_str().to_owned(),
                        "--null".into(),
                        "-T".into(),
                        "-".into(),
                    ],
                    Some(&files),
                    67_108_864,
                    remaining_timeout_seconds(deadline, 120),
                )?);
            }
        } else {
            tag = if let Some(tag) = &args.tag {
                tag.clone()
            } else {
                latest_release_tag(&runner, remaining_timeout_seconds(deadline, 30))?
            };
            selection = UpgradeSelection::Release(&tag);
            upgrade_version = Some(tag.trim_start_matches('v').to_owned());
            install_args.extend(["--tag".into(), tag.as_str().into()]);
            script = remote_upgrade_script(&tag).into_bytes();
        }
        let ssh = if fabric.peers.is_empty() {
            None
        } else {
            Some(
                provenant_fabric_runtime::hosts::discover_ssh_executable(
                    fabric.ssh_executable.as_deref(),
                )
                .map_err(|error| error.to_string())?,
            )
        };
        // Pass complete shell code as an argument, leaving stdin closed for children.
        let script = String::from_utf8(script).map_err(|error| error.to_string())?;
        let mut local: Vec<std::ffi::OsString> = vec![
            "/bin/sh".into(),
            "-c".into(),
            script.clone().into(),
            "install.sh".into(),
        ];
        local.extend(install_args.clone());
        local.extend([
            "--state-dir".into(),
            targets.roots.state.as_path().as_os_str().to_owned(),
        ]);
        let mut commands: Vec<(String, Vec<std::ffi::OsString>, &[u8])> =
            vec![("local".to_owned(), local, &[])];
        // `--host` selects which registered peers to upgrade; no selection
        // (or `all`) keeps the whole fleet. Smoke placement is a separate
        // `--verify-host` flag carried in `args.host`.
        let selected_hosts = selected_upgrade_hosts(&args);
        // Construct the entire fleet before running either phase.
        for (name, peer) in fabric.peers {
            if selected_hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.contains(&name))
            {
                continue;
            }
            let (command, input) = if let Some(archive) = &source_archive {
                (
                    format!(
                        "set -eu; scratch=$(mktemp -d); trap 'rm -rf \"$scratch\"' 0; tar -xzf - -C \"$scratch\"; git -C \"$scratch\" init -q </dev/null; git -C \"$scratch\" add -f . </dev/null; sh \"$scratch/install.sh\" --upgrade --non-interactive {} --source \"$scratch\"",
                        if args.yes { "--yes" } else { "" },
                    ),
                    archive.as_slice(),
                )
            } else {
                let command = format!(
                    "sh -c '{}' install.sh {}",
                    script.replace('\'', "'\\''"),
                    install_args
                        .iter()
                        .map(|arg| {
                            format!("'{}'", arg.to_string_lossy().replace('\'', "'\\''"))
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                (command, &[][..])
            };
            let argv = vec![
                ssh.as_ref()
                    .ok_or("SSH unavailable")?
                    .as_os_str()
                    .to_owned(),
                "-T".into(),
                "-oBatchMode=yes".into(),
                format!("-oConnectTimeout={}", peer.connect_timeout_seconds).into(),
                "--".into(),
                peer.destination.into(),
                command.into(),
            ];
            commands.push((name, argv, input));
        }
        // Check every reachable host before installing on any host.
        let mut results = Vec::new();
        let mut pending_hosts = std::collections::BTreeMap::new();
        for (name, argv, input) in &commands {
            let mut preflight = argv.clone();
            if name == "local" {
                preflight.push("--preflight-only".into());
            } else {
                let last = preflight.last_mut().ok_or("missing SSH command")?;
                last.push(" --preflight-only </dev/null");
            }
            let host = run_upgrade_host(
                &runner,
                name.clone(),
                &preflight,
                Some(*input),
                remaining_timeout_seconds(deadline, 3_600),
            );
            if host.pending {
                warn(selection.unreachable_peer_warning(&host.host, args.yes));
                pending_hosts.insert(name.clone(), host);
            } else if !host.success {
                results.extend(pending_hosts.into_values());
                results.push(host);
                return Ok(results);
            }
        }
        for (name, argv, input) in commands {
            if let Some(host) = pending_hosts.remove(&name) {
                results.push(host);
                continue;
            }
            let host = run_upgrade_host(
                &runner,
                name,
                &argv,
                Some(input),
                remaining_timeout_seconds(deadline, 3_600),
            );
            let failed = !host.success && !host.pending;
            if host.pending {
                warn(selection.unreachable_peer_warning(&host.host, args.yes));
            }
            results.push(host);
            if failed {
                break;
            }
        }
        Ok(results)
    })();
    match upgraded {
        Err(message) => fail(
            "upgrade",
            Outcome::Error,
            "UPGRADE_FAILED",
            &message,
            provenant_records::command_result::NextStep::condition(
                "inspect the reported failure, resolve it, then rerun `provenant upgrade`",
            ),
            globals,
        ),
        Ok(mut hosts) => {
            // A timeout that lands after the CLI cut-over is a stalled app
            // refresh, not a failed host. The receipt changed, or the last named
            // step is an app step; either proves the CLI install committed.
            let receipt_after = read_install_receipt(&targets).ok().flatten();
            let receipt_changed = receipt_after
                .as_ref()
                .is_some_and(|after| after.source_digest != receipt_before.source_digest);
            for host in &mut hosts {
                if timed_out_after_cli_install(host, receipt_changed) {
                    host.success = true;
                    host.output.insert_str(
                        0,
                        "Warning: the CLI install completed; the app refresh did not finish. Rerun `provenant upgrade` to resume it.\n",
                    );
                }
            }
            if args.verify && hosts.iter().all(|host| host.success || host.pending) {
                let verified = runner_for_verify(&targets).and_then(|runner| {
                    verify_installed_smoke(
                        &runner,
                        &environment,
                        &targets,
                        &args,
                        remaining_timeout_seconds(deadline, 3_700),
                    )
                });
                match verified {
                    Ok(output) => hosts.push(HostUpgrade {
                        host: "smoke".into(),
                        success: true,
                        pending: false,
                        output,
                        phase: HostPhase::Verify,
                        timed_out: false,
                        app: None,
                    }),
                    Err(output) => hosts.push(HostUpgrade {
                        host: "smoke".into(),
                        success: false,
                        pending: false,
                        output,
                        phase: HostPhase::Verify,
                        timed_out: false,
                        app: None,
                    }),
                }
            }
            let local_installed = hosts
                .iter()
                .any(|host| host.host == "local" && host.success);
            let app_status = if local_installed {
                upgrade_version
                    .as_deref()
                    .and_then(|version| apps::status(&targets.home, version))
            } else {
                None
            };
            if let Some(local) = hosts.iter_mut().find(|host| host.host == "local") {
                local.app = app_status;
            }
            let success = hosts.iter().all(|host| host.success || host.pending);
            let mut human = render_upgrade_hosts(&hosts, globals.full);
            // One release line leads compact output; --full keeps the per-file
            // counts and capability notices that the host detail already has.
            if !globals.full
                && let Some(version) = &upgrade_version
            {
                human.insert_str(0, &format!("provenant {version}\n"));
            }
            if let Some(warning) = &version_warning {
                human.push_str(&format!("  Warning: {warning}\n"));
            }
            let result = if success {
                CommandResult::new("upgrade", Outcome::Ok, serde_json::json!({"hosts": hosts}))
            } else {
                failed_upgrade_result(hosts)
            };
            emit(&result, globals, &human, false)
        }
    }
}
