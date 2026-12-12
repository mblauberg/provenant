//! Compose filesystem inventories without initialising any state owners.
use crate::roots;
use provenant_cli::{Globals, RenderError, RenderMode};
use provenant_confinement::{UtilityBudget, UtilityRuntime, cache::CacheGcPolicy};
use provenant_core::{ActorId, CancelToken, Clock, ProjectId};
use provenant_os::{clock::SystemClock, disk::DiskReport, exec::SystemExecutor, fs::Directory};
use provenant_records::warning::{self, RESULT_TOO_LARGE, Warning};
use provenant_records::{CommandError, CommandResult, Outcome};
use provenant_run::{ExecutionContext, Request, RunStore};
use std::{io, path::Path, time::Duration};

// The command's own result streams are the render seam for this reader.
#[allow(clippy::disallowed_methods)]
pub fn run(globals: &Globals) -> u8 {
    let mut result = match collect(globals) {
        Ok(report) => CommandResult::new("disk report", Outcome::Ok, Some(report)),
        Err(error) => {
            let outcome = if matches!(
                error.downcast_ref::<roots::RootError>(),
                Some(roots::RootError::Checkout | roots::RootError::State(_))
            ) {
                Outcome::Invalid
            } else {
                Outcome::Error
            };
            let mut result = CommandResult::new("disk report", outcome, None);
            result.error = Some(CommandError::new(
                "DISK",
                error.to_string(),
                None,
                vec![provenant_records::command_result::NextStep::condition(
                    if outcome == Outcome::Invalid {
                        crate::REPAIR_ROOT
                    } else {
                        crate::REPAIR_IO
                    },
                )],
            ));
            result
        }
    };
    let human = if globals.json {
        String::new()
    } else {
        match result.data.as_ref().map(serde_json::to_value).transpose() {
            Ok(Some(value)) => human_report(value),
            Ok(None) => String::new(),
            Err(error) => {
                result.status = Outcome::Error;
                result.data = None;
                result.error = Some(CommandError::new(
                    "ENCODE",
                    error.to_string(),
                    None,
                    vec![provenant_records::command_result::NextStep::condition(
                        "rerun `provenant disk report --json`, or report the encoding failure if it persists",
                    )],
                ));
                String::new()
            }
        }
    };
    render(
        &result,
        globals,
        &human,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

/// `terse` prints a nested object as one escaped JSON string, so the volume and
/// class totals are split out and printed as plain key-value lines.
fn human_report(mut value: serde_json::Value) -> String {
    let volume = value.as_object_mut().and_then(|map| map.remove("volume"));
    let totals = value.as_object_mut().and_then(|map| map.remove("totals"));
    let payload = value.as_object_mut().and_then(|map| map.remove("payload"));
    let mut text = provenant_cli::terse(&value);
    if let Some(volume) = volume {
        text.push_str(&format!("volume {}", provenant_cli::terse(&volume)));
    }
    if let Some(serde_json::Value::Object(totals)) = totals {
        for (class, total) in totals {
            text.push_str(&format!("total {class} {}", provenant_cli::terse(&total)));
        }
    }
    if let Some(payload) = payload {
        text.push_str(&format!("payload {}", provenant_cli::terse(&payload)));
    }
    text
}

// Deliberately use the bounded renderer directly: overflow publication creates
// state and is forbidden for this command, even on its failure paths. An
// oversized report is bounded and warned about, never refused.
fn render(
    result: &CommandResult<Option<DiskReport>>,
    globals: &provenant_cli::Globals,
    human: &str,
    stdout: &mut impl io::Write,
    stderr: &mut impl io::Write,
) -> u8 {
    let json = globals.json;
    let full_bytes = serde_json::to_vec(result)
        .map(|bytes| bytes.len())
        .unwrap_or(0);
    // The result's size is a bound on the result, not on how it is presented:
    // a compact view of an oversized result is still an oversized result.
    let oversized = !json && full_bytes > provenant_cli::MAX_RESULT_BYTES;
    const SOURCE: &str = "COMMAND_RESULT_MAX_BYTES";
    // `disk report` takes no narrowing flags; point at a real, read-only
    // command that previews reclaim candidates instead of naming flags it
    // does not have.
    const REPAIR: &str = "preview reclaim candidates with `provenant gc --dry-run`";
    let clipped;
    let mode = if oversized {
        let (text, omitted) =
            provenant_cli::clip_for_output(human, provenant_cli::MAX_RESULT_BYTES);
        clipped = text;
        warning::warn(capped_warning(omitted));
        globals.render_mode(&clipped, true, None)
    } else {
        globals.render_mode(human, true, None)
    };
    let rendered = if !json && result.error.is_some() {
        provenant_cli::render(result, mode, stderr)
    } else {
        provenant_cli::render(result, mode, stdout)
    };
    match rendered {
        Ok(()) => provenant_cli::exit_status(&result.status),
        Err(RenderError::TooLarge) => {
            // JSON cannot be clipped mid-object: page a bounded marker instead.
            // The cap notice is a typed warning on the bounded envelope, never
            // a bare line on stderr under `--json`.
            // Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
            let omitted = full_bytes.saturating_sub(provenant_cli::MAX_RESULT_BYTES);
            let marker = serde_json::json!({
                "truncated": true,
                "omitted_bytes": omitted,
                "source": SOURCE,
                "repair": REPAIR,
            });
            let mut bounded = CommandResult::new("disk report", result.status, Some(marker));
            bounded.error = result
                .error
                .as_ref()
                .map(|error| provenant_cli::bounded_error(error, 512));
            bounded.warnings = take_cap_warning(capped_warning(omitted));
            let _ = provenant_cli::render(&bounded, RenderMode::Json, stdout);
            provenant_cli::exit_status(&result.status)
        }
        Err(error) => {
            let mut failure = CommandResult::new("disk report", Outcome::Error, ());
            failure.error = Some(CommandError::new(
                "IO",
                error.to_string(),
                None,
                vec![provenant_records::command_result::NextStep::condition(
                    crate::REPAIR_IO,
                )],
            ));
            if json {
                let _ = provenant_cli::render(&failure, RenderMode::Json, stdout);
            } else {
                let _ = provenant_cli::render(
                    &failure,
                    RenderMode::Human {
                        text: "",
                        read_only: true,
                        summary: None,
                    },
                    stderr,
                );
            }
            3
        }
    }
}

/// The one warning for a capped disk report: names the rule, the source that
/// set the cap, the omitted size and the way to narrow the report.
/// Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
fn capped_warning(omitted: usize) -> Warning {
    Warning::new(
        RESULT_TOO_LARGE,
        format!("[RESULT_TOO_LARGE] disk report exceeds 1 MiB (source: COMMAND_RESULT_MAX_BYTES); showing a bounded view with {omitted} bytes omitted"),
     provenant_records::warning::detected_source(RESULT_TOO_LARGE))
    .next_step(provenant_records::command_result::NextStep::condition("preview reclaim candidates with `provenant gc --dry-run`"))
}

/// Raise the cap notice through the one typed warning seam, then take it back
/// for the bounded envelope. Under `--json` the binary edge holds it, so it
/// travels in `envelope[warnings]` and stderr stays clean; in human mode the
/// sink prints it as it arrives. A direct caller without a sink still gets the
/// typed value on its envelope rather than a bare line.
/// Spec: docs/specs/cli.md#warnings-are-typed-values
fn take_cap_warning(notice: Warning) -> Vec<Warning> {
    warning::warn(notice.clone());
    let mut held = crate::output::take_warnings();
    if !held
        .iter()
        .any(|warning| warning.code.as_ref() == RESULT_TOO_LARGE.as_str())
    {
        held.push(notice);
    }
    held
}

fn collect(globals: &Globals) -> Result<DiskReport, Box<dyn std::error::Error>> {
    let resolved = roots::resolve(
        globals,
        roots::Workspace::Checkout,
        roots::Product::Required,
    )?;
    collect_resolved(
        &resolved.roots,
        &resolved.home,
        &resolved.project,
        COMMAND_WALK_BUDGET,
    )
}

/// How long the command walks the state tree before it reports what it
/// measured and says the rest was not reached.
const COMMAND_WALK_BUDGET: Duration = Duration::from_secs(2);

fn collect_resolved(
    roots: &provenant_core::Roots,
    home: &Path,
    project: &Path,
    walk_budget: Duration,
) -> Result<DiskReport, Box<dyn std::error::Error>> {
    let state = roots.state.as_path();
    // A missing state directory is an empty inventory, not an invitation to
    // create it. Report available space from its nearest existing ancestor.
    let volume_path = state
        .ancestors()
        .find(|path| path.is_dir())
        .ok_or("missing volume")?;
    let volume = Directory::open_anchor(volume_path)?;
    let mut report = DiskReport::with_walk_budget(
        volume_path.into(),
        volume.available_bytes()?,
        50_000,
        walk_budget,
    );
    let clock = SystemClock;
    let cancel = CancelToken::new();
    let mut policy = CacheGcPolicy {
        idle_before_ns: Some(
            i128::from(clock.wall_now()?.as_micros()) * 1000 - 7 * 86_400 * 1_000_000_000_i128,
        ),
        dry_run: true,
        protected_owners: Default::default(),
        project_owners: Default::default(),
        selected_only: false,
        foreign_idle_before_ns: None,
    };
    let inventory = (|| -> Result<_, Box<dyn std::error::Error>> {
        let git = provenant_os::git::git_executable().ok_or("Git executable unavailable")?;
        let utility = UtilityRuntime::read_only(git, state)?;
        let executor = SystemExecutor::new(1)?;
        let budget = UtilityBudget::bounded(Duration::from_secs(5))?;
        let repo = utility.open_repo(&executor, project, budget, &cancel)?;
        let registration = (|| -> Result<_, Box<dyn std::error::Error>> {
            let location = if repo.private_git_dir() == repo.common_git_dir() {
                provenant_config::ProjectLocation::from_verified_primary_checkout(
                    repo.common_git_dir(),
                    repo.root_path(),
                )?
            } else {
                provenant_config::ProjectLocation::new(repo.common_git_dir())?
            };
            let Some(binding) = provenant_config::lookup_project(roots, &location)? else {
                return Ok(None);
            };
            let project_state = Directory::open_anchor(state)?
                .open_verified_directory(std::ffi::OsStr::new("worktrees"))?
                .open_verified_directory(std::ffi::OsStr::new(&binding.project_id().to_string()))?;
            Ok(Some((binding, project_state)))
        })();
        let registration = match registration {
            Ok(registration) => registration,
            Err(error)
                if error
                    .downcast_ref::<provenant_os::fs::FsError>()
                    .is_some_and(|error| error.is_not_found()) =>
            {
                None
            }
            Err(error) => {
                report.error(state, error);
                None
            }
        };
        let workers = provenant_confinement::worktrees::CensusPolicyWorkers::from_roots(
            &provenant_confinement::worktrees::SystemWorkerObserver,
            roots,
        )?;
        Ok(provenant_confinement::disk::worktrees(
            &repo,
            &utility,
            &executor,
            budget,
            &cancel,
            &mut report,
            (
                registration.as_ref().map(|(_, directory)| directory),
                &workers,
            ),
        )?)
    })();
    match inventory {
        Ok(worktrees) => {
            for info in worktrees {
                if !info.occupancy.is_available() {
                    policy
                        .protected_owners
                        .insert(info.path.clone(), info.occupancy);
                }
                policy.project_owners.insert(info.path);
            }
        }
        Err(error) => report.error(project, error),
    }
    provenant_confinement::disk::lane_caches(home, &policy, &mut report);
    // Physical inventory spans all projects. These inert IDs are never used
    // for a scoped record read, identity publication or write.
    let context = ExecutionContext {
        state_root: roots.state.clone(),
        project_id: ProjectId::from_bytes([0; 16]),
        actor_id: ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let request = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let indexed = match RunStore::open_disk_read_only(&context, &request) {
        Ok(Some(store)) => match store.disk_usage(&mut report) {
            Ok(()) => true,
            Err(error) => {
                report.error(state, error);
                false
            }
        },
        Ok(None) => false,
        Err(error) => {
            report.error(state, error);
            false
        }
    };
    if !indexed && let Err(error) = RunStore::disk_usage_unindexed(&roots.state, &mut report) {
        report.error(state, error);
    }
    other_state(state, &mut report);
    report.finish();
    Ok(report)
}

fn other_state(path: &Path, report: &mut DiskReport) {
    let directory = match Directory::open_anchor(path) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return,
        Err(error) => {
            report.error(path, error);
            return;
        }
    };
    let names = match directory
        .entries()
        .and_then(|names| names.collect::<provenant_os::fs::Result<Vec<_>>>())
    {
        Ok(mut names) => {
            names.sort();
            names
        }
        Err(error) => {
            report.error(path, error);
            return;
        }
    };
    let mut other = provenant_os::disk::DiskEntry {
        class: "other_state".into(),
        path: path.into(),
        ..Default::default()
    };
    let mut observed = false;
    for name in names {
        // `attempt-scratch` is already measured as attempt_tmp by the run
        // store scan; folding it in here would count the same bytes twice.
        if name != "attempts"
            && name != "children"
            && name != provenant_run::ATTEMPT_SCRATCH
            && !name
                .to_str()
                .is_some_and(|name| name.starts_with("run.sqlite3"))
        {
            report.measure_into_at(&mut other, &directory, &name, &path.join(&name));
            observed = true;
        }
    }
    if observed {
        report.add_rollup(other);
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)] // The worktree driver includes this module without libtest.
    use super::*;

    /// A walk budget a loaded host cannot exhaust, so a test that asserts the
    /// report has no errors measures the tree and not the machine's load.
    const TEST_WALK_BUDGET: Duration = Duration::from_secs(3_600);

    #[test]
    fn human_report_prints_volume_and_totals_as_key_value_lines() {
        let text = human_report(serde_json::json!({
            "schema_version": 1,
            "volume": {"path": "/volume", "available_bytes": 5},
            "totals": {"worktree": {"count": 1, "allocated_bytes": 2, "unshared_bytes": 3}},
            "entries": [],
            "errors": []
        }));
        assert!(text.contains("\nvolume "), "{text}");
        assert!(
            text.contains("path=/volume") && text.contains("available_bytes=5"),
            "{text}"
        );
        assert!(text.contains("\ntotal worktree "), "{text}");
        assert!(
            text.contains("count=1") && text.contains("unshared_bytes=3"),
            "{text}"
        );
        assert!(!text.contains('\\'), "escaped JSON leaked: {text}");
    }

    #[test]
    fn disk_report_inventories_worktrees_and_unindexed_state_without_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{collections::BTreeMap, fs, path::PathBuf};
        fn snapshot(path: &Path) -> io::Result<BTreeMap<PathBuf, Vec<u8>>> {
            let mut result = BTreeMap::new();
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    result.insert(path.clone(), Vec::new());
                    result.extend(snapshot(&path)?);
                } else if entry.file_type()?.is_file() {
                    result.insert(path.clone(), fs::read(&path)?);
                }
            }
            Ok(result)
        }
        fn changed_paths(
            before: &BTreeMap<PathBuf, Vec<u8>>,
            after: &BTreeMap<PathBuf, Vec<u8>>,
        ) -> Vec<String> {
            let changed = before
                .iter()
                .filter(|(path, bytes)| after.get(*path) != Some(*bytes))
                .map(|(path, _)| format!("changed or removed {}", path.display()));
            let added = after
                .keys()
                .filter(|path| !before.contains_key(*path))
                .map(|path| format!("added {}", path.display()));
            // Bound the CI message; a fixture tree change rarely needs more.
            changed.chain(added).take(20).collect()
        }
        let rig = crate::worktree_tests::repository()?;
        // The rig's own state holds fixture configuration; this report reads a
        // state root that does not exist yet.
        let state = rig.root.join("unindexed-state");
        let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
        inputs.state_dir = Some(state.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let before = snapshot(&rig.root)?;
        let report = collect_resolved(&roots, &rig.home, &rig.project, TEST_WALK_BUDGET)?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!state.exists());
        let changed = changed_paths(&before, &snapshot(&rig.root)?);
        assert!(changed.is_empty(), "report changed files: {changed:?}");
        assert_eq!(report.totals["worktree"].count, 1);
        let main = report
            .entries
            .iter()
            .find(|entry| entry.class == "worktree")
            .ok_or("main worktree")?;
        assert_eq!(main.merged, None);
        assert!(serde_json::to_value(main)?.get("merged").is_none());

        fs::create_dir_all(rig.project.join(".worktrees"))?;
        crate::worktree_tests::git(
            &rig,
            &[
                "worktree",
                "add",
                "-b",
                "disk-fixture",
                ".worktrees/disk-fixture",
            ],
        )?;
        fs::write(
            rig.project.join(".worktrees/disk-fixture/payload"),
            vec![1; 8192],
        )?;
        for root in [
            &rig.project,
            &rig.project.join(".worktrees/disk-fixture"),
            &state,
        ] {
            fs::create_dir_all(root.join("target"))?;
            fs::write(root.join("target/CACHEDIR.TAG"), "cache")?;
        }
        fs::create_dir_all(state.join("attempt-scratch/attempt/tmp"))?;
        fs::create_dir_all(state.join("attempts/attempt/scratch"))?;
        fs::write(state.join("attempt-scratch/attempt/tmp/keep"), "unindexed")?;
        fs::write(state.join("config.toml"), "schema_version = 1\n")?;
        for index in 0..50 {
            fs::write(state.join(format!("metadata-{index}")), "state")?;
        }
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        // A project identity need not have any worktree registry yet.
        let location = provenant_config::ProjectLocation::new(rig.project.join(".git"))?;
        let _binding = provenant_config::bind_project(&roots, location)?;
        let before = snapshot(&rig.root)?;
        let report = collect_resolved(&roots, &rig.home, &rig.project, TEST_WALK_BUDGET)?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let changed = changed_paths(&before, &snapshot(&rig.root)?);
        assert!(changed.is_empty(), "report changed files: {changed:?}");
        assert_eq!(report.totals["worktree"].count, 2);
        assert_eq!(report.totals["attempt_tmp"].count, 1);
        assert_eq!(report.totals["other_state"].count, 1);
        let linked = report
            .entries
            .iter()
            .find(|e| e.path.ends_with(".worktrees/disk-fixture"))
            .ok_or("linked worktree")?;
        assert!(linked.allocated_bytes >= 8192);
        assert_eq!(linked.merged, Some(true));
        let main = report
            .entries
            .iter()
            .find(|entry| entry.path == rig.project)
            .ok_or("main worktree")?;
        assert_eq!(main.merged, None);
        assert!(
            report
                .entries
                .iter()
                .filter(|e| e.class == "attempt_tmp")
                .all(|e| e.leak.is_none())
        );
        // The scratch payload is reported once as attempt_tmp, never again in
        // the other_state rollup over the same state root.
        let scratch_bytes = report.totals["attempt_tmp"].allocated_bytes;
        fs::remove_file(state.join("attempt-scratch/attempt/tmp/keep"))?;
        let after = collect_resolved(&roots, &rig.home, &rig.project, TEST_WALK_BUDGET)?;
        assert!(
            after.totals["attempt_tmp"].allocated_bytes < scratch_bytes,
            "removing scratch must shrink attempt_tmp"
        );
        assert_eq!(
            report.totals["other_state"].allocated_bytes,
            after.totals["other_state"].allocated_bytes,
            "attempt-scratch must not be counted in other_state"
        );
        let envelope = CommandResult::new("disk report", Outcome::Ok, Some(report));
        let mut output = Vec::new();
        assert_eq!(
            render(
                &envelope,
                &provenant_cli::Globals {
                    json: true,
                    full: true,
                    ..Default::default()
                },
                "",
                &mut output,
                &mut Vec::new()
            ),
            0
        );
        let json: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(json["command"], "disk report");
        assert_eq!(json["data"]["schema_version"], 1);
        let entries = json["data"]["entries"].as_array().ok_or("entries")?;
        let targets: Vec<_> = entries
            .iter()
            .filter(|entry| entry["class"] == "host_target")
            .collect();
        assert_eq!(
            targets
                .iter()
                .filter_map(|entry| entry["path"].as_str())
                .map(PathBuf::from)
                .collect::<std::collections::BTreeSet<_>>(),
            [
                rig.project.join("target"),
                rig.project.join(".worktrees/disk-fixture/target"),
                state.join("target")
            ]
            .into_iter()
            .collect()
        );
        for target in targets {
            let path = Path::new(target["path"].as_str().ok_or("target path")?);
            assert!(target.get("reclaim").is_none());
            if path == state.join("target") {
                assert!(target.get("owner").is_none());
                assert!(target.get("writer").is_none());
            } else {
                let worktree = entries
                    .iter()
                    .find(|entry| {
                        entry["class"] == "worktree"
                            && entry["path"].as_str().map(Path::new) == path.parent()
                    })
                    .ok_or("target's worktree")?;
                assert_eq!(target["owner"], worktree["path"]);
                assert!(matches!(
                    worktree["writer"].as_str(),
                    Some("live" | "free" | "unknown")
                ));
                assert_eq!(target["writer"], worktree["writer"]);
            }
        }
        assert!(json["data"]["volume"]["available_bytes"].is_u64());
        for key in ["method", "volume", "entries", "totals", "errors"] {
            assert!(!json["data"][key].is_null(), "missing {key}");
        }
        Ok(())
    }

    #[test]
    fn disk_report_for_many_runs_stays_small_in_both_render_modes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt};
        const RUNS: u64 = 100;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let state = root.join("state");
        let mut inputs = provenant_core::RootInputs::new(root.join("home"), root.join("project"));
        inputs.state_dir = Some(state.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        fs::create_dir_all(state.join("children"))?;
        // Mostly empty files and directories exercise physical classification
        // without SQLite inserts or provider setup. Only the first and last
        // runs need payload blocks to check that folding preserves bytes.
        fs::write(state.join("run.sqlite3"), [])?;
        fs::write(state.join("config.toml"), [])?;
        let mut expected = BTreeMap::<&str, u64>::new();
        for index in 0..RUNS {
            let contents: &[u8] = if index == 0 || index == RUNS - 1 {
                &[7; 4096]
            } else {
                &[]
            };
            let attempt = state.join(format!("attempts/{index}"));
            fs::create_dir_all(&attempt)?;
            for (name, class) in [("result.md", "other_state"), ("stdout.log", "attempt_logs")] {
                let part = attempt.join(name);
                fs::write(&part, contents)?;
                *expected.entry(class).or_default() += fs::symlink_metadata(part)?.blocks() * 512;
            }
            let child = state.join(format!("children/{index}"));
            fs::create_dir(&child)?;
            if !contents.is_empty() {
                let payload = child.join("payload");
                fs::write(&payload, contents)?;
                *expected.entry("child_store").or_default() +=
                    fs::symlink_metadata(payload)?.blocks() * 512;
            }
            *expected.entry("child_store").or_default() +=
                fs::symlink_metadata(child)?.blocks() * 512;
        }
        for name in ["run.sqlite3", "config.toml"] {
            *expected.entry("other_state").or_default() +=
                fs::symlink_metadata(state.join(name))?.blocks() * 512;
        }
        let mut report = DiskReport::new(state.clone(), 0);
        RunStore::disk_usage_unindexed(&roots.state, &mut report)?;
        other_state(&state, &mut report);
        // Capture all original byte observations before publication compacts
        // rows, including APFS private sizes and newest-write timestamps.
        let mut before = BTreeMap::<String, (u64, u64, u64, i128)>::new();
        for entry in &report.entries {
            let total = before.entry(entry.class.clone()).or_default();
            total.0 += entry.count.unwrap_or(1);
            total.1 += entry.allocated_bytes;
            total.2 += entry.unshared_bytes;
            total.3 = total.3.max(entry.newest_write_ns);
        }
        report.finish();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            report
                .entries
                .iter()
                .map(|entry| entry.class.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            ["attempt_logs", "child_store", "other_state"]
                .into_iter()
                .collect()
        );
        // Folding into rollups is free to group files as it likes; it must
        // keep every observed count and byte, and one row per child store.
        assert_eq!(report.totals["child_store"].count, RUNS);
        for entry in &report.entries {
            let total = &report.totals[&entry.class];
            assert!(total.allocated_bytes > 0);
            assert_eq!(total.allocated_bytes, expected[entry.class.as_str()]);
            assert_eq!(
                (
                    total.count,
                    total.allocated_bytes,
                    total.unshared_bytes,
                    entry.newest_write_ns
                ),
                before[&entry.class]
            );
        }
        let value = serde_json::to_value(&report)?;
        report.finish();
        assert_eq!(serde_json::to_value(&report)?, value);
        let result = CommandResult::new("disk report", Outcome::Ok, Some(report));
        let human = provenant_cli::terse(&value);
        for json in [true, false] {
            let mut output = Vec::new();
            let mut errors = Vec::new();
            assert_eq!(
                render(
                    &result,
                    &provenant_cli::Globals {
                        json,
                        full: true,
                        ..Default::default()
                    },
                    &human,
                    &mut output,
                    &mut errors
                ),
                0
            );
            assert!(errors.is_empty());
            assert!(!output.is_empty());
            assert!(output.len() < RUNS as usize * 16, "{} bytes", output.len());
        }
        Ok(())
    }
    #[test]
    // Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
    fn disk_overflow_warns_and_bounds_without_publishing() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut report = DiskReport::new("/fixture".into(), 0);
        report.error("/fixture", "x".repeat(provenant_cli::MAX_RESULT_BYTES));
        let result = CommandResult::new("disk report", Outcome::Ok, Some(report));
        let mut output = Vec::new();
        let mut errors = Vec::new();
        assert_eq!(
            render(
                &result,
                &provenant_cli::Globals {
                    json: true,
                    full: true,
                    ..Default::default()
                },
                "",
                &mut output,
                &mut errors
            ),
            0
        );
        let value: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(value["command"], "disk report");
        assert_eq!(value["data"]["truncated"], true);
        assert!(value["data"]["omitted_bytes"].as_u64().unwrap() > 0);
        assert!(value["error"].is_null());
        // Spec: docs/specs/cli.md#warnings-are-typed-values
        assert!(
            value["warnings"]
                .as_array()
                .ok_or("warnings")?
                .iter()
                .any(|warning| warning["code"] == "RESULT_TOO_LARGE"),
            "{value}"
        );
        assert!(errors.is_empty(), "{}", String::from_utf8_lossy(&errors));
        Ok(())
    }
}
