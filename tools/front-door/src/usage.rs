//! Local demand counters. The command edge decides what to count and renders
//! the report; telemetry owns the log.
use crate::roots::{self, Product, Resolved, Workspace};
use provenant_cli::{Globals, Stats};
use provenant_core::{ProjectId, Roots};
use provenant_records::{CommandResult, Outcome};
use provenant_telemetry::usage::{self, EVENT_KINDS};

pub fn attribution_enabled(roots: &Roots) -> bool {
    provenant_cli::config_reads::read_for(roots, "knobs")
        .ok()
        .and_then(|config| config.knobs.get("usage.project_attribution").cloned())
        .and_then(|knob| knob.value.as_bool())
        .unwrap_or(false)
}

pub fn project_id(resolved: &Resolved) -> Option<ProjectId> {
    if !attribution_enabled(&resolved.roots) {
        return None;
    }
    use std::time::Duration;
    let git = provenant_os::git::git_executable()?;
    let runtime =
        provenant_confinement::UtilityRuntime::read_only(git, resolved.roots.state.as_path())
            .ok()?;
    let executor = provenant_os::exec::SystemExecutor::new(1).ok()?;
    let budget = provenant_confinement::UtilityBudget::bounded(Duration::from_secs(1)).ok()?;
    let location = runtime
        .project_location(
            &executor,
            &resolved.project,
            budget,
            &provenant_core::CancelToken::new(),
        )
        .ok()?
        .location;
    provenant_config::lookup_project(&resolved.roots, &location)
        .ok()?
        .map(|binding| binding.project_id())
}

/// Every installed CLI verb, so unused units report zero calls.
fn inventory() -> Vec<(String, String)> {
    provenant_cli::usage_verbs()
        .into_iter()
        .map(|verb| (EVENT_KINDS[0].into(), verb))
        .collect()
}

pub fn run(stats: &Stats, globals: &Globals) -> u8 {
    let Ok(resolved) = roots::resolve(globals, Workspace::Directory, Product::Optional) else {
        return crate::fail(
            "telemetry stats",
            Outcome::Error,
            "ROOT",
            "cannot resolve usage state root",
            crate::REPAIR_ROOT,
            globals,
        );
    };
    match usage::report(&resolved.roots, inventory(), stats.since, stats.until) {
        Ok(data) => {
            let text = data
                .units
                .iter()
                .map(|unit| {
                    let project = unit
                        .project_id
                        .map(|id| format!("  project={id}"))
                        .unwrap_or_default();
                    format!("{:>8}  {}  {}{project}\n", unit.calls, unit.kind, unit.unit)
                })
                .collect::<String>();
            crate::emit(
                &CommandResult::new("telemetry stats", Outcome::Ok, data),
                globals,
                &text,
                true,
            )
        }
        Err(error) => crate::fail(
            "telemetry stats",
            Outcome::Error,
            "USAGE",
            &error.to_string(),
            "check the reported usage store error, then rerun `provenant telemetry stats`",
            globals,
        ),
    }
}

/// Ingest native Claude sessions into the state root's token store. Registered
/// and other `~/.claude*` directories locate transcripts; identity comes only
/// from a chair session record and otherwise stays typed unknown.
pub fn ingest_native(
    roots: &Roots,
    home: &std::path::Path,
    provider: Option<&str>,
    since: Option<jiff::Timestamp>,
    deadline: Option<provenant_core::MonoTime>,
    incremental: bool,
) -> Result<provenant_telemetry::ingest::Report, String> {
    use provenant_telemetry::ingest;
    let config = provenant_cli::config_reads::read_for(roots, "telemetry")
        .map_err(|error| error.to_string())?;
    let directories: Vec<std::path::PathBuf> = config
        .domains
        .accounts
        .entries
        .values()
        .filter(|entry| entry.adapter == ingest::PROVIDER)
        .flat_map(|entry| {
            std::iter::once(entry.directory.clone()).chain(entry.directories.iter().cloned())
        })
        .collect();
    let dirs = ingest::config_dirs(&directories, home);
    let mut chairs = std::collections::BTreeMap::new();
    for chair in usage::chair_sessions(roots, jiff::Timestamp::MIN, jiff::Timestamp::MAX)
        .map_err(|error| error.to_string())?
    {
        merge_chair_identity(&mut chairs, chair.session, chair.account_identity);
    }
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(roots.state.as_path())
            .map_err(|error| format!("cannot create the state directory: {error}"))?;
    }
    ingest::ingest(
        roots,
        &ingest::Request {
            dirs: &dirs,
            chair_sessions: &chairs,
            provider,
            since,
            deadline,
            incremental,
        },
    )
    .map_err(|error| error.to_string())
}

fn merge_chair_identity(
    chairs: &mut std::collections::BTreeMap<String, provenant_telemetry::usage::AccountIdentity>,
    session: String,
    incoming: provenant_telemetry::usage::AccountIdentity,
) {
    use provenant_records::Identity;
    use std::collections::btree_map::Entry;

    match chairs.entry(session) {
        Entry::Vacant(entry) => {
            entry.insert(incoming);
        }
        Entry::Occupied(mut entry) => {
            let current = entry.get().clone();
            if matches!(
                &current.identity,
                Identity::Unknown {
                    reason: provenant_records::UnknownIdentityReason::ConflictingProviderIdentity,
                }
            ) {
                return;
            }
            match (
                matches!(&current.identity, Identity::Known { .. }),
                matches!(&incoming.identity, Identity::Known { .. }),
            ) {
                (true, true) if current != incoming => {
                    *entry.get_mut() =
                        provenant_telemetry::usage::AccountIdentity::conflicting_provider_observations();
                }
                (false, true) => {
                    *entry.get_mut() = incoming;
                }
                _ => {}
            }
        }
    }
}

/// Arguments for the detached ingest worker. Separated from spawning so the
/// hook path can be pinned without starting a process in a test harness.
pub(crate) fn ingest_worker_argv(
    executable: &std::path::Path,
    state: &std::path::Path,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    vec![
        executable.as_os_str().to_owned(),
        OsString::from("--state-dir"),
        state.as_os_str().to_owned(),
        OsString::from("telemetry"),
        OsString::from("ingest"),
        OsString::from("--incremental"),
    ]
}

/// A worker that finished within this window makes another pointless: the next
/// one resumes the same cursors and reads what arrived since. Readers are
/// reports over whole days, so a few minutes of delay changes nothing.
const INGEST_HOOK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Queue usage ingest without doing it on the hook path. The worker resumes
/// durable per-transcript cursors and has no `since` window, so a large
/// transcript set cannot hold the chair hook. The hook returns as soon as the
/// child is queued, and queues nothing within [`INGEST_HOOK_INTERVAL`] of the
/// last finished run; every failure is advisory.
pub fn ingest_after_chair_hook(globals: &Globals) -> bool {
    let Ok(resolved) = roots::resolve(globals, Workspace::Directory, Product::Optional) else {
        return false;
    };
    if provenant_telemetry::ingest::finished_within(
        &resolved.roots,
        INGEST_HOOK_INTERVAL,
        &provenant_os::clock::SystemClock::new(),
    ) {
        return false;
    }
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    provenant_os::exec::spawn_detached(
        &ingest_worker_argv(&executable, resolved.roots.state.as_path()),
        &resolved.home,
    )
    .is_ok()
}

pub fn ingest(cmd: &provenant_cli::Ingest, globals: &Globals) -> u8 {
    let Ok(resolved) = roots::resolve(globals, Workspace::Directory, Product::Optional) else {
        return crate::fail(
            "telemetry ingest",
            Outcome::Error,
            "ROOT",
            "cannot resolve the state root",
            crate::REPAIR_ROOT,
            globals,
        );
    };
    match ingest_native(
        &resolved.roots,
        &resolved.home,
        cmd.provider.as_deref(),
        cmd.since,
        None,
        cmd.incremental,
    ) {
        Ok(report) => {
            let mut text = format!(
                "Ingested {} new of {} messages ({} already recorded) from {} directories\n",
                report.added, report.messages, report.already_present, report.directories
            );
            for (account, count) in &report.accounts {
                text.push_str(&format!("{:>8} new  {account}\n", count.added));
            }
            if report.store_full {
                text.push_str("The ingest store is full; some messages were not recorded\n");
            }
            crate::emit(
                &CommandResult::new(
                    "telemetry ingest",
                    Outcome::Ok,
                    serde_json::to_value(&report).ok(),
                ),
                globals,
                &text,
                false,
            )
        }
        Err(message) => crate::fail(
            "telemetry ingest",
            Outcome::Error,
            "INGEST",
            &message,
            "check the reported transcript or store error, then rerun `provenant telemetry ingest`",
            globals,
        ),
    }
}

/// Record only native attempt identifiers and routing metadata.
pub fn native(cmd: provenant_cli::Native, globals: &Globals) -> u8 {
    use provenant_core::Clock;
    use provenant_telemetry::native_attempts::{self, Attempt, End, Settlement};
    let settling = matches!(&cmd, provenant_cli::Native::End { .. });
    let action = match &cmd {
        provenant_cli::Native::Start { .. } => "native start",
        provenant_cli::Native::End { .. } => "native end",
    };
    let result = (|| -> Result<(), String> {
        let resolved = roots::resolve(globals, Workspace::Directory, Product::Optional)
            .map_err(|error| error.to_string())?;
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(resolved.roots.state.as_path())
            .map_err(|error| error.to_string())?;
        let config = native_attempts::config_key(
            &resolved
                .claude_config
                .unwrap_or_else(|| resolved.home.join(".claude")),
        );
        let now = provenant_os::clock::SystemClock::new()
            .wall_now()
            .map_err(|error| error.to_string())?
            .as_timestamp()
            .to_string();
        match cmd {
            provenant_cli::Native::Start {
                id,
                session,
                alias,
                model,
                effort,
            } => native_attempts::start(
                &resolved.roots,
                Attempt {
                    extra: Default::default(),
                    id,
                    session,
                    alias,
                    model,
                    effort,
                    config,
                    started_at: now,
                    ended_at: None,
                    settlement: None,
                    agent_id: None,
                },
            ),
            provenant_cli::Native::End {
                id,
                session,
                agent,
                settlement,
            } => native_attempts::end(
                &resolved.roots,
                End {
                    config: &config,
                    session: &session,
                    id: &id,
                    ended_at: &now,
                    settlement: match settlement {
                        provenant_cli::NativeSettlement::Succeeded => Settlement::Succeeded,
                        provenant_cli::NativeSettlement::Failed => Settlement::Failed,
                        provenant_cli::NativeSettlement::Cancelled => Settlement::Cancelled,
                    },
                    agent_id: agent.as_deref(),
                },
            ),
        }
        .map_err(|error| error.to_string())
    })();
    if settling && result.is_ok() {
        ingest_after_chair_hook(globals);
    }
    match result {
        Ok(()) => crate::emit(
            &CommandResult::new(action, Outcome::Ok, serde_json::json!({"recorded": true})),
            globals,
            "recorded\n",
            false,
        ),
        Err(error) => crate::fail(
            action,
            Outcome::Error,
            "NATIVE_ATTEMPT",
            &error,
            "correct the reported native attempt condition, then retry the hook",
            globals,
        ),
    }
}

#[cfg(test)]
// The worktree driver includes this module without libtest.
#[allow(dead_code, unused_imports)]
mod tests {
    use super::*;
    use provenant_core::{PathResolver, RootInputs};
    use std::path::{Path, PathBuf};
    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
    struct Resolver;
    impl PathResolver for Resolver {
        fn resolve_existing_ancestor(&self, path: &Path) -> std::io::Result<PathBuf> {
            Ok(path.to_owned())
        }
    }

    #[test]
    fn chair_hook_ingest_is_queued_as_an_incremental_worker() {
        let argv = ingest_worker_argv(
            std::path::Path::new("/bin/provenant"),
            std::path::Path::new("/private/state"),
        );
        let words: Vec<_> = argv
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            words,
            [
                "/bin/provenant",
                "--state-dir",
                "/private/state",
                "telemetry",
                "ingest",
                "--incremental"
            ]
        );
        // No --since: the worker resumes durable cursors rather than rescanning
        // a 24-hour window on the hook path.
        assert!(!words.iter().any(|word| word == "--since"));
    }

    #[test]
    fn conflicting_session_identities_become_unknown_without_losing_unambiguous_enrichment() {
        use provenant_telemetry::usage::AccountIdentity;

        let first = AccountIdentity::provider_observation("claude", "account-a");
        let second = AccountIdentity::provider_observation("claude", "account-b");
        let mut chairs = std::collections::BTreeMap::new();
        merge_chair_identity(&mut chairs, "session".into(), AccountIdentity::unknown());
        merge_chair_identity(&mut chairs, "session".into(), first.clone());
        assert_eq!(chairs["session"], first);

        merge_chair_identity(&mut chairs, "session".into(), second);
        assert_eq!(
            chairs["session"],
            AccountIdentity::conflicting_provider_observations()
        );
        merge_chair_identity(&mut chairs, "session".into(), first);
        assert_eq!(
            chairs["session"],
            AccountIdentity::conflicting_provider_observations()
        );
    }

    #[test]
    fn project_attribution_requires_the_knob_and_an_available_resolver() -> Result {
        let temp = tempfile::tempdir()?;
        let base = &std::fs::canonicalize(temp.path())?;
        let mut inputs = RootInputs::new(base.join("home"), base.join("checkout"));
        inputs.state_dir = Some(base.join("state"));
        let roots = inputs.resolve(&Resolver)?;
        std::fs::create_dir(roots.state.as_path())?;
        std::fs::set_permissions(
            roots.state.as_path(),
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )?;
        let project = base.join("project");
        std::fs::create_dir(&project)?;
        let location = provenant_config::ProjectLocation::new(&project)?;
        let binding = provenant_config::bind_project(&roots, location)?;
        let expected_id = binding.project_id();
        let resolved = Resolved {
            assets: base.join("checkout"),
            home: base.join("home"),
            project,
            roots,
            claude_config: None,
            codex_home: None,
        };
        assert!(!attribution_enabled(&resolved.roots));
        assert_eq!(project_id(&resolved), None);
        std::fs::write(
            resolved.roots.state.as_path().join("config.toml"),
            "schema_version = 1\n[knobs]\n\"usage.project_attribution\" = true\n",
        )?;
        assert!(attribution_enabled(&resolved.roots));
        // No Git installation means best-effort attribution stays unavailable.
        let expected = provenant_os::git::git_executable().map(|_| expected_id);
        assert_eq!(project_id(&resolved), expected);
        Ok(())
    }
}
