// Integration fixtures use real time to bound process coordination.
#![allow(clippy::disallowed_methods)]

#[path = "../tests/support/mod.rs"]
pub(super) mod support;
use provenant_core::Clock;
use provenant_os::exec::{ExecOutcome, Executor};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use support::{Result, TestRig, code};

fn isolated_writer_access_receipt() -> provenant_records::LaneAccessReceipt {
    provenant_records::LaneAccessReceipt {
        access: provenant_records::LaneAccess::Isolated,
        source: provenant_records::Layer::Default,
        key: "lanes.access".into(),
        extra: Default::default(),
    }
}

fn writer_access_receipt_for_plan(
    plan: &provenant_confinement::ConfinedPlan,
) -> provenant_records::LaneAccessReceipt {
    plan.permissions()
        .policy
        .as_ref()
        .map(|policy| policy.mandatory().lane_access().clone())
        .unwrap_or_else(isolated_writer_access_receipt)
}

mod writer_cases;
use writer_cases::*;
mod gc_cases;
use gc_cases::*;
mod worktree_cases;
use worktree_cases::*;
mod lane_cases;
pub(crate) use lane_cases::lane_provider;
use lane_cases::*;
mod graph_cases;
use graph_cases::*;

// Only the harness=false target dispatches with these seams. The installed
// binary has no fixture flag, feature or environment override.
struct FreeWorkers;
impl provenant_confinement::worktrees::WorkerObserver for FreeWorkers {
    fn observe_roots(
        &self,
        roots: &[std::path::PathBuf],
    ) -> std::collections::BTreeMap<std::path::PathBuf, provenant_confinement::worktrees::Occupancy>
    {
        roots
            .iter()
            .cloned()
            .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
            .collect()
    }
}

struct UnknownWorkers;
impl provenant_confinement::worktrees::WorkerObserver for UnknownWorkers {
    fn observe_roots(
        &self,
        roots: &[PathBuf],
    ) -> BTreeMap<PathBuf, provenant_confinement::worktrees::Occupancy> {
        static OBSERVATIONS: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let late = std::env::var("FIXTURE_UNKNOWN_WORKERS").is_ok_and(|mode| mode == "late");
        let free = late && OBSERVATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2;
        roots
            .iter()
            .cloned()
            .map(|root| {
                let observed = if free {
                    provenant_confinement::worktrees::Occupancy::Available
                } else {
                    provenant_confinement::worktrees::Occupancy::census_unknown(
                        root.clone(),
                        "fixture census unavailable",
                    )
                };
                (root, observed)
            })
            .collect()
    }
}

/// The driver's seams: free workers, the recorded boot and a holder that can
/// crash after durable exit.
struct Fixture;
/// Admission capacity is synthetic; process identity remains real for custody.
pub(crate) struct FixtureResources;
impl provenant_run::Resources for FixtureResources {
    fn observe_process(&self, pid: i64) -> provenant_supervisor::census::ProcessObservation {
        use provenant_supervisor::census::ProcessObserver;
        provenant_supervisor::fixture::RecordedBootObserver.observe(pid)
    }
    fn memory(&self) -> std::io::Result<provenant_os::sys::resources::MemorySample> {
        Ok(provenant_os::sys::resources::MemorySample {
            available_bytes: 100,
            total_bytes: 100,
        })
    }
    fn disk(&self, _: &provenant_os::fs::Directory) -> std::io::Result<u64> {
        Ok(u64::MAX)
    }
}
impl crate::Process for Fixture {
    fn admission_resources(&self) -> &dyn provenant_run::Resources {
        &FixtureResources
    }
    fn workers(&self) -> &'static dyn provenant_confinement::worktrees::WorkerObserver {
        if std::env::var_os("FIXTURE_UNKNOWN_WORKERS").is_some() {
            &UnknownWorkers
        } else if std::env::var_os("FIXTURE_SYSTEM_WORKERS").is_some() {
            &provenant_confinement::worktrees::SystemWorkerObserver
        } else {
            &FreeWorkers
        }
    }
    fn holder(
        &self,
        holder: &dyn provenant_supervisor::Holder,
        guard: &mut dyn FnMut(&dyn provenant_supervisor::Holder) -> u8,
    ) -> u8 {
        guard(&FixtureHolder(holder))
    }
    fn supervise(
        &self,
        descriptors: &[OsString],
        mut hooks: provenant_supervisor::GuardianHooks<'_>,
    ) -> provenant_supervisor::custody::Result<()> {
        hooks.observer = Some(&provenant_supervisor::fixture::RecordedBootObserver);
        provenant_supervisor::supervise(descriptors, hooks)
    }
}

/// The worktree driver's entry. Its children re-enter it as the fake
/// provider or as the command edge with fixture seams. `production_binary` is
/// the driver's Cargo-provided path; the library cannot read that target-local
/// env itself, so fixtures that launch the real CLI take the explicit value.
pub fn main(production_binary: Option<PathBuf>) -> std::process::ExitCode {
    use std::process::ExitCode;
    support::set_production_binary(production_binary);
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = args.first().and_then(|arg| arg.to_str());
    let exit = |role: &str, result: Result| match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "{role}: {error}");
            ExitCode::FAILURE
        }
    };
    match first {
        // Fake provider identity probes for production account observation.
        Some("--version") => {
            let _ = writeln!(std::io::stdout().lock(), "fixture-provider 1.0.0");
            ExitCode::SUCCESS
        }
        Some("auth") => {
            let _ = writeln!(
                std::io::stdout().lock(),
                r#"{{"loggedIn":true,"email":"fixture@example.test"}}"#
            );
            ExitCode::SUCCESS
        }
        // The compose fixture's lanes run in its `compose` worktree; other
        // provider fixtures exercise lane startup and nesting.
        Some("exec")
            if std::env::current_dir().is_ok_and(|cwd| cwd.ends_with(".worktrees/compose")) =>
        {
            exit("compose provider", crate::compose_tests::provider())
        }
        Some("exec" | "-p") => exit("lane provider", lane_provider()),
        Some("--writer-provider") => exit("writer provider", provider(&args)),
        // Bind a Unix-domain socket at the given path and connect to it.
        Some("--bind-socket") => exit("bind socket", bind_socket(&args)),
        // The fake forge command port re-enters this harness and its existing fake `gh`.
        Some("--forge-port") => {
            let text = args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            match support::fake_forge_port(&text) {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    let _ = writeln!(std::io::stderr().lock(), "fake forge port: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        // The fake `gh` of the `land` fixtures.
        Some("pr" | "repo" | "api") => {
            let args: Vec<String> = std::env::args().skip(1).collect();
            match crate::pr_land_tests::fake_gh(&args) {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    let _ = writeln!(std::io::stderr().lock(), "fake gh: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        // The branch deletion of `land` with another process acting after
        // the cleanup check: `--land-race <merged head> [<git argument>...]`.
        Some("--land-race") => {
            let result = (|| -> Result<String> {
                let merged = args.get(1).and_then(|arg| arg.to_str()).ok_or("head")?;
                let between: Vec<&str> =
                    args.iter().skip(2).filter_map(|arg| arg.to_str()).collect();
                let state = std::env::var_os("PROVENANT_STATE_DIR").ok_or("state dir")?;
                let (status, detail) = crate::pr::land::delete_after_check(
                    &std::env::current_dir()?,
                    std::path::Path::new(&state),
                    merged.parse()?,
                    &between,
                )
                .map_err(|error| error.to_string())?;
                Ok(format!("{status}\n{detail}\n"))
            })();
            match result {
                Ok(text) => {
                    let _ = write!(std::io::stdout().lock(), "{text}");
                    ExitCode::SUCCESS
                }
                Err(error) => exit("land race", Err(error)),
            }
        }
        Some("--admission-only") => {
            let args = args.into_iter().skip(1);
            ExitCode::from(provenant_cli::run::with_deferred_provider_launch(|| {
                let (parsed, warnings) =
                    provenant_records::warning::capture(|| provenant_cli::parse(args));
                crate::dispatch(parsed, &Fixture, warnings)
            }))
        }
        Some("--state-dir" | "internal" | "admit") => {
            let (parsed, warnings) =
                provenant_records::warning::capture(|| provenant_cli::parse(args));
            let code = crate::dispatch(parsed, &Fixture, warnings);
            // A fixture-only observation after the real command has rendered.
            if let Some(path) = std::env::var_os("FIXTURE_LAND_CWD_FILE") {
                let result = std::env::current_dir()
                    .and_then(|cwd| fs::write(path, cwd.as_os_str().as_encoded_bytes()));
                if let Err(error) = result {
                    return exit("land cwd", Err(error.into()));
                }
            }
            ExitCode::from(code)
        }
        _ => exit(
            "worktree integration",
            suite(&args).map_err(|error| error.into()),
        ),
    }
}

/// The lane probe's socket step: `sun_path` on Darwin holds 103 bytes and a
/// terminator, so a lane `TMPDIR` that is too long fails here.
fn bind_socket(args: &[std::ffi::OsString]) -> Result {
    use std::os::unix::net::{UnixListener, UnixStream};
    let path = Path::new(args.get(1).ok_or("socket path")?);
    let length = path.as_os_str().len();
    if length >= 104 {
        return Err(format!("socket path is {length} bytes").into());
    }
    let listener = UnixListener::bind(path)?;
    drop(UnixStream::connect(path)?);
    listener.accept()?;
    fs::remove_file(path)?;
    writeln!(std::io::stdout().lock(), "lane-socket: PASS {length}")?;
    Ok(())
}

fn suite(args: &[std::ffi::OsString]) -> std::io::Result<()> {
    provenant_supervisor::fixture::run_libtest(
        args,
        &[
            "graph_stop_cancels_live_delivery_fetch",
            "gc_fetches_default_and_removes_only_clean_merged_worktrees",
            "gc_output_requires_terminal_lanes_and_respects_keep_recent_dirty_and_links",
            "gc_collects_a_settled_lane_whose_completion_attempt_failed",
            "completion_and_sweep_retain_unlanded_or_dirty_lanes",
            "gc_collects_a_fast_forwarded_lane_its_settlement_missed",
            "gc_reports_settled_lane_store_error_and_continues",
            "gc_disk_alert_is_once_per_dip_and_manual_preview_does_not_latch",
            "graph_run_refuses_unavailable_reader_route",
            "gc_reports_terminal_tmp_details_and_compact_text_count",
            "gc_bounded_passes_collect_settled_scratch_and_keep_busy_custody",
            "gc_preview_budget_ends_only_its_class",
            "lane_prepare_isolates_nested_state",
            "lane_prepare_isolates_nested_claude_state",
            "lane_prepare_isolates_nested_writer_state",
            "lane_prepare_isolates_nested_publishing_state",
            "read_only_dispatch_applies_bound_git_and_project_writes",
            "writer_dispatch_creates_no_lane_cache_and_narrow_provider_state",
            "writer_graph_output_preserves_lens_diff_base",
            "writer_dispatch_edits_a_linked_worktree",
            "shared_holders_both_launch_and_removal_refused_while_holder_is_live",
            "writer_settlement_merges_upstream_advance",
            "writer_terminal_retains_sequencer_state",
            "writer_production_plan_denies_outside_writes",
            "writer_reconcile_keeps_unfinished_cherry_pick_and_releases",
            "recreated_worktree_accepts_writer_after_settlement",
            "existing_branch_behind_base_warns_and_keeps_its_tip",
            "existing_branch_containing_base_launches_without_a_behind_warning",
            "unrelated_base_refuses_and_names_worktree",
            "create_reuses_a_clean_worktree_and_names_an_existing_conflict",
            "create_from_remote_base_reports_ok_and_exists",
            "create_list_and_remove_a_managed_worktree",
            "naming_and_post_create_ports_are_advisory_and_evidenced",
            "gc_floor_checkpoint_fires_below_floor_only",
            "gc_free_floor_bounded_join_fails_when_sweep_is_held",
            "gc_cleanup_below_floor_starts_a_sweep",
            "gc_idle_keeps_live_and_unobservable_writers_and_removes_free_cache",
            "scheduled_gc_runs_outside_a_checkout_and_obeys_disable_and_writer_locks",
            "gc_trims_lane_build_directories_to_the_cap_and_spares_held_locks",
            "gc_reports_transient_and_preserves_unobserved_project_array",
            "gc_pressure_collects_only_the_selected_primary_project",
            "gc_sweep_budget_stops_then_resumes",
            "gc_preview_reports_import_pins_and_apply_removes_them",
            "gc_refuses_unbound_bare_projects",
            "gc_collects_bound_bare_worktrees",
            "provider_retention_classes_sweep_host_and_refuse_replaced_roots",
            "merged_pruning_keeps_dirty_unmerged_and_out_of_scope_worktrees",
            "status_and_worktree_list_report_stranded_work",
            "status_omits_stranded_work_with_a_live_lane",
            "status_reports_in_progress_merge_with_edits",
            "status_reports_dirty_detached_worktree",
            "gc_keeps_and_names_stranded_work",
            "merged_pruning_deletes_a_merged_branch_without_a_worktree",
            "remove_by_name_follows_the_branch_merge_state",
            "remove_by_name_deletes_a_branch_fully_contained_in_integration",
            "remove_resolves_directory_names_and_remote_integration_refs",
            "escaping_branch_is_invalid_and_writes_no_checkout_outside_worktree_root",
            "dispatch_into_git_worktree_without_prior_state",
            "dispatch_into_git_worktree_beside_managed_tree",
            "cross_project_writer_names_both_projects",
            "git_created_and_recreated_worktrees_are_dispatchable",
            "pr_land_merges_then_fetches_fast_forwards_and_prunes",
            "pr_land_default_batch_gates_then_cleans_up",
            "pr_land_prunes_the_selected_merged_worktree",
            "pr_land_from_lane_ignores_only_its_callers",
            "pr_land_refuses_incomplete_worker_census",
            "pr_land_canonicalises_quoted_worktree_paths",
            "pr_land_uses_writer_lock_and_preserves_attempt_recovery_evidence",
            "pr_land_writer_lock_preserves_dirty_and_output_cases",
            "pr_land_dirty_primary_does_not_block_later_batches",
            "pr_land_recovery_uses_recorded_merged_head",
            "pr_land_preserves_terminal_writer_evidence_in_host_store",
            "pr_land_primary_with_separate_git_directory",
            "pr_land_out_of_tree_with_separate_git_directory",
            "pr_land_refuses_each_unsafe_step_and_reports_the_rest",
            "pr_land_changes_nothing_when_the_merge_does_not_happen",
            "pr_land_default_batch_preserves_checkout_when_publication_is_unknown",
            "pr_land_leaves_a_local_namesake_of_a_fork_branch_alone",
            "pr_land_leaves_a_reused_branch_name_alone",
            "pr_land_deletes_an_unregistered_branch_only_at_the_merged_head",
            "pr_land_refuses_branch_deletion_for_a_live_slot_lease",
            "pr_land_keeps_a_branch_held_by_a_paused_rebase",
            "pr_land_keeps_a_branch_held_by_a_bisect",
            "pr_land_keeps_a_branch_held_in_a_checkout_that_went_away",
            "pr_land_refuses_when_a_worktree_entry_cannot_be_read",
            "pr_land_refuses_when_worktree_state_is_malformed",
            "pr_open_refuses_what_the_receipts_cannot_support",
            "pr_contribution_roundtrip",
            "pr_contribution_unbound_project",
            "pr_contribution_land_warns_when_binding_fails",
            "land_binding_never_reads_or_warns_about_other_prs",
        ],
        |name| {
            let result = match name {
                "land_binding_never_reads_or_warns_about_other_prs" => crate::pr_land_tests::land_binding_never_reads_or_warns_about_other_prs(),
                "pr_contribution_land_warns_when_binding_fails" => crate::pr_land_tests::pr_contribution_land_warns_when_binding_fails(),
                "pr_contribution_unbound_project" => crate::pr_land_tests::pr_contribution_unbound_project(),
                "pr_contribution_roundtrip" => crate::pr_land_tests::pr_contribution_roundtrip(),
                "graph_stop_cancels_live_delivery_fetch" => graph_stop_cancels_live_delivery_fetch(),
                "gc_fetches_default_and_removes_only_clean_merged_worktrees" => gc_fetches_default_and_removes_only_clean_merged_worktrees(),
                "gc_output_requires_terminal_lanes_and_respects_keep_recent_dirty_and_links" => gc_output_requires_terminal_lanes_and_respects_keep_recent_dirty_and_links(),
                "gc_collects_a_settled_lane_whose_completion_attempt_failed" => gc_collects_a_settled_lane_whose_completion_attempt_failed(),
                "completion_and_sweep_retain_unlanded_or_dirty_lanes" => completion_and_sweep_retain_unlanded_or_dirty_lanes(),
                "gc_collects_a_fast_forwarded_lane_its_settlement_missed" => gc_collects_a_fast_forwarded_lane_its_settlement_missed(),
                "gc_reports_settled_lane_store_error_and_continues" => gc_reports_settled_lane_store_error_and_continues(),
                "gc_disk_alert_is_once_per_dip_and_manual_preview_does_not_latch" => gc_disk_alert_is_once_per_dip_and_manual_preview_does_not_latch(),
                "graph_run_refuses_unavailable_reader_route" => {
                    graph_run_refuses_unavailable_reader_route()
                }
                "gc_reports_terminal_tmp_details_and_compact_text_count" => gc_reports_terminal_tmp_details_and_compact_text_count(),
                "gc_bounded_passes_collect_settled_scratch_and_keep_busy_custody" => gc_bounded_passes_collect_settled_scratch_and_keep_busy_custody(),
                "gc_preview_budget_ends_only_its_class" => gc_preview_budget_ends_only_its_class(),
                "lane_prepare_isolates_nested_state" => lane_prepare_isolates_nested_state(),
                "lane_prepare_isolates_nested_claude_state" => lane_prepare_isolates_nested_claude_state(),
                "lane_prepare_isolates_nested_writer_state" => {
                    lane_prepare_isolates_nested_writer_state()
                }
                "lane_prepare_isolates_nested_publishing_state" => {
                    lane_prepare_isolates_nested_publishing_state()
                }
                "read_only_dispatch_applies_bound_git_and_project_writes" => {
                    crate::compose_tests::read_only_dispatch_applies_bound_git_and_project_writes()
                }
                "writer_dispatch_creates_no_lane_cache_and_narrow_provider_state" => {
                    crate::compose_tests::writer_dispatch_creates_no_lane_cache_and_narrow_provider_state(
                    )
                }
                "writer_graph_output_preserves_lens_diff_base" => {
                    crate::fabric::peer_tests::writer_graph_output_preserves_lens_diff_base()
                }
                "writer_dispatch_edits_a_linked_worktree" => {
                    writer_dispatch_edits_a_linked_worktree()
                }
                "shared_holders_both_launch_and_removal_refused_while_holder_is_live" => {
                    shared_holders_both_launch_and_removal_refused_while_holder_is_live()
                }
                "writer_settlement_merges_upstream_advance" => {
                    writer_settlement_merges_upstream_advance()
                }
                "writer_terminal_retains_sequencer_state" => {
                    writer_terminal_retains_sequencer_state()
                }
                "writer_production_plan_denies_outside_writes" => {
                    writer_production_plan_denies_outside_writes()
                }
                "writer_reconcile_keeps_unfinished_cherry_pick_and_releases" => {
                    writer_reconcile_keeps_unfinished_cherry_pick_and_releases()
                }
                "recreated_worktree_accepts_writer_after_settlement" => {
                    recreated_worktree_accepts_writer_after_settlement()
                }
                "existing_branch_behind_base_warns_and_keeps_its_tip" => {
                    existing_branch_behind_base_warns_and_keeps_its_tip()
                }
                "existing_branch_containing_base_launches_without_a_behind_warning" => {
                    existing_branch_containing_base_launches_without_a_behind_warning()
                }
                "unrelated_base_refuses_and_names_worktree" => {
                    unrelated_base_refuses_and_names_worktree()
                }
                "create_reuses_a_clean_worktree_and_names_an_existing_conflict" => {
                    create_reuses_a_clean_worktree_and_names_an_existing_conflict()
                }
                "create_from_remote_base_reports_ok_and_exists" => create_from_remote_base_reports_ok_and_exists(),
                "create_list_and_remove_a_managed_worktree" => {
                    create_list_and_remove_a_managed_worktree()
                }
                "naming_and_post_create_ports_are_advisory_and_evidenced" => {
                    naming_and_post_create_ports_are_advisory_and_evidenced()
                }
                "gc_floor_checkpoint_fires_below_floor_only" => {
                    gc_floor_checkpoint_fires_below_floor_only()
                }
                "gc_free_floor_bounded_join_fails_when_sweep_is_held" => {
                    gc_free_floor_bounded_join_fails_when_sweep_is_held()
                }
                "gc_cleanup_below_floor_starts_a_sweep" => gc_cleanup_below_floor_starts_a_sweep(),
                "gc_idle_keeps_live_and_unobservable_writers_and_removes_free_cache" => {
                    gc_idle_keeps_live_and_unobservable_writers_and_removes_free_cache()
                }
                "provider_retention_classes_sweep_host_and_refuse_replaced_roots" => {
                    crate::provider_retention::provider_retention_classes_sweep_host_and_refuse_replaced_roots()
                }
                "gc_pressure_collects_only_the_selected_primary_project" => gc_pressure_collects_only_the_selected_primary_project(),
                "gc_sweep_budget_stops_then_resumes" => gc_sweep_budget_stops_then_resumes(),
                "gc_preview_reports_import_pins_and_apply_removes_them" => {
                    gc_preview_reports_import_pins_and_apply_removes_them()
                }
                "gc_refuses_unbound_bare_projects" => gc_refuses_unbound_bare_projects(),
                "gc_collects_bound_bare_worktrees" => gc_collects_bound_bare_worktrees(),
                "gc_reports_transient_and_preserves_unobserved_project_array" => gc_reports_transient_and_preserves_unobserved_project_array(),
                "scheduled_gc_runs_outside_a_checkout_and_obeys_disable_and_writer_locks" => {
                    scheduled_gc_runs_outside_a_checkout_and_obeys_disable_and_writer_locks()
                }
                "gc_trims_lane_build_directories_to_the_cap_and_spares_held_locks" => {
                    gc_trims_lane_build_directories_to_the_cap_and_spares_held_locks()
                }
                "merged_pruning_keeps_dirty_unmerged_and_out_of_scope_worktrees" => {
                    merged_pruning_keeps_dirty_unmerged_and_out_of_scope_worktrees()
                }
                "status_and_worktree_list_report_stranded_work" => {
                    status_and_worktree_list_report_stranded_work()
                }
                "status_omits_stranded_work_with_a_live_lane" => {
                    status_omits_stranded_work_with_a_live_lane()
                }
                "status_reports_in_progress_merge_with_edits" => {
                    status_reports_in_progress_merge_with_edits()
                }
                "status_reports_dirty_detached_worktree" => {
                    status_reports_dirty_detached_worktree()
                }
                "gc_keeps_and_names_stranded_work" => gc_keeps_and_names_stranded_work(),
                "merged_pruning_deletes_a_merged_branch_without_a_worktree" => {
                    merged_pruning_deletes_a_merged_branch_without_a_worktree()
                }
                "remove_by_name_follows_the_branch_merge_state" => {
                    remove_by_name_follows_the_branch_merge_state()
                }
                "remove_by_name_deletes_a_branch_fully_contained_in_integration" => {
                    remove_by_name_deletes_a_branch_fully_contained_in_integration()
                }
                "remove_resolves_directory_names_and_remote_integration_refs" => {
                    remove_resolves_directory_names_and_remote_integration_refs()
                }
                "pr_land_default_batch_gates_then_cleans_up" => {
                    crate::pr_land_tests::pr_land_default_batch_gates_then_cleans_up()
                }
                "pr_land_merges_then_fetches_fast_forwards_and_prunes" => {
                    crate::pr_land_tests::pr_land_merges_then_fetches_fast_forwards_and_prunes()
                }
                "pr_land_prunes_the_selected_merged_worktree" => {
                    crate::pr_land_tests::pr_land_prunes_the_selected_merged_worktree()
                }
                "pr_land_from_lane_ignores_only_its_callers" => crate::pr_land_tests::pr_land_from_lane_ignores_only_its_callers(),
                "pr_land_refuses_incomplete_worker_census" => crate::pr_land_tests::pr_land_refuses_incomplete_worker_census(),
                "pr_land_canonicalises_quoted_worktree_paths" => crate::pr_land_tests::pr_land_canonicalises_quoted_worktree_paths(),
                "pr_land_uses_writer_lock_and_preserves_attempt_recovery_evidence" => crate::pr_land_tests::pr_land_uses_writer_lock_and_preserves_attempt_recovery_evidence(),
                "pr_land_writer_lock_preserves_dirty_and_output_cases" => crate::pr_land_tests::pr_land_writer_lock_preserves_dirty_and_output_cases(),
                "pr_land_dirty_primary_does_not_block_later_batches" => crate::pr_land_tests::pr_land_dirty_primary_does_not_block_later_batches(),
                "pr_land_recovery_uses_recorded_merged_head" => crate::pr_land_tests::pr_land_recovery_uses_recorded_merged_head(),
                "pr_land_preserves_terminal_writer_evidence_in_host_store" => crate::pr_land_tests::pr_land_preserves_terminal_writer_evidence_in_host_store(),
                "pr_land_refuses_each_unsafe_step_and_reports_the_rest" => {
                    crate::pr_land_tests::pr_land_refuses_each_unsafe_step_and_reports_the_rest()
                }
                "pr_land_primary_with_separate_git_directory" => crate::pr_land_tests::pr_land_primary_with_separate_git_directory(),
                "pr_land_out_of_tree_with_separate_git_directory" => crate::pr_land_tests::pr_land_out_of_tree_with_separate_git_directory(),
                "pr_open_refuses_what_the_receipts_cannot_support" => {
                    crate::pr_land_tests::pr_open_refuses_what_the_receipts_cannot_support()
                }
                "pr_land_default_batch_preserves_checkout_when_publication_is_unknown" => crate::pr_land_tests::pr_land_default_batch_preserves_checkout_when_publication_is_unknown(),
                "pr_land_changes_nothing_when_the_merge_does_not_happen" => {
                    crate::pr_land_tests::pr_land_changes_nothing_when_the_merge_does_not_happen()
                }
                "pr_land_leaves_a_reused_branch_name_alone" => {
                    crate::pr_land_tests::pr_land_leaves_a_reused_branch_name_alone()
                }
                "pr_land_deletes_an_unregistered_branch_only_at_the_merged_head" => {
                    crate::pr_land_tests::pr_land_deletes_an_unregistered_branch_only_at_the_merged_head()
                }
                "pr_land_refuses_branch_deletion_for_a_live_slot_lease" => {
                    crate::pr_land_tests::pr_land_refuses_branch_deletion_for_a_live_slot_lease()
                }
                "pr_land_keeps_a_branch_held_by_a_paused_rebase" => {
                    crate::pr_land_tests::pr_land_keeps_a_branch_held_by_a_paused_rebase()
                }
                "pr_land_keeps_a_branch_held_by_a_bisect" => {
                    crate::pr_land_tests::pr_land_keeps_a_branch_held_by_a_bisect()
                }
                "pr_land_keeps_a_branch_held_in_a_checkout_that_went_away" => {
                    crate::pr_land_tests::pr_land_keeps_a_branch_held_in_a_checkout_that_went_away()
                }
                "pr_land_refuses_when_a_worktree_entry_cannot_be_read" => {
                    crate::pr_land_tests::pr_land_refuses_when_a_worktree_entry_cannot_be_read()
                }
                "pr_land_refuses_when_worktree_state_is_malformed" => {
                    crate::pr_land_tests::pr_land_refuses_when_worktree_state_is_malformed()
                }
                "pr_land_leaves_a_local_namesake_of_a_fork_branch_alone" => {
                    crate::pr_land_tests::pr_land_leaves_a_local_namesake_of_a_fork_branch_alone()
                }
                "dispatch_into_git_worktree_without_prior_state" => {
                    dispatch_into_git_worktree_without_prior_state()
                }
                "dispatch_into_git_worktree_beside_managed_tree" => {
                    dispatch_into_git_worktree_beside_managed_tree()
                }
                "cross_project_writer_names_both_projects" => {
                    cross_project_writer_names_both_projects()
                }
                "git_created_and_recreated_worktrees_are_dispatchable" => {
                    git_created_and_recreated_worktrees_are_dispatchable()
                }
                _ => escaping_branch_is_invalid_and_writes_no_checkout_outside_worktree_root(),
            };
            result.map_err(|error| std::io::Error::other(error.to_string()))
        },
    )
}

pub(super) fn command(rig: &TestRig, args: &[&str]) -> Result<ExecOutcome> {
    let mut argv = vec![
        std::ffi::OsString::from("--state-dir"),
        rig.state.clone().into_os_string(),
    ];
    argv.extend(args.iter().map(std::ffi::OsString::from));
    rig.execute_os(&std::env::current_exe()?, &argv, None)
}

pub(super) fn git(rig: &TestRig, args: &[&str]) -> Result<String> {
    let git = provenant_os::git::git_executable().ok_or("Git executable unavailable")?;
    let output = rig.execute(&git, args, None)?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    Ok(String::from_utf8(output.stdout.bytes)?.trim().to_owned())
}

pub(super) fn repository() -> Result<TestRig> {
    let rig = TestRig::new()?;
    support::configure_fake_forge_ports(&rig.state, &rig.project, &std::env::current_exe()?)?;
    git(&rig, &["config", "user.name", "Fixture"])?;
    git(&rig, &["config", "user.email", "fixture@example.invalid"])?;
    // Detached auto-maintenance would write locks while tests snapshot the tree.
    git(&rig, &["config", "maintenance.auto", "false"])?;
    git(&rig, &["config", "gc.auto", "0"])?;
    git(&rig, &["checkout", "-q", "-b", "main"])?;
    fs::write(rig.project.join(".gitignore"), ".worktrees/\n")?;
    for name in [
        "AGENTS.md",
        "nested/AGENTS.md",
        ".claude/settings.json",
        ".github/workflows/check.yml",
    ] {
        let path = rig.project.join(name);
        fs::create_dir_all(path.parent().ok_or("fixture parent")?)?;
        fs::write(path, b"baseline instruction")?;
    }
    git(&rig, &["add", "."])?;
    git(&rig, &["commit", "-qm", "Initial"])?;
    Ok(rig)
}

pub(super) fn writer_backend_available() -> Result<bool> {
    if !cfg!(target_os = "macos") {
        return Ok(false);
    }
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let cancel = provenant_core::CancelToken::new();
    let backend = provenant_confinement::permissions::system_backend(
        &provenant_confinement::permissions::BackendContext {
            executor: &executor,
            cancel: &cancel,
            #[cfg(target_os = "macos")]
            env: &[],
        },
    );
    match backend {
        Ok(_) => Ok(true),
        Err(error) => {
            provenant_test_support::skip_sandbox_dependent_test(format!(
                "writer fixture skipped: {error}"
            ))?;
            Ok(false)
        }
    }
}

/// Run Git against a live attempt's private ref and object view, bound to its
/// worktree. Every writer attempt commits to its own candidate Git; settlement
/// verifies and publishes it into the host branch.
fn lane_git(
    rig: &TestRig,
    context: &provenant_run::ExecutionContext,
    attempt: provenant_core::AttemptId,
    worktree: &Path,
    args: &[&str],
) -> Result<String> {
    let git =
        provenant_os::git::resolve_git_executable(None).ok_or("Git executable unavailable")?;
    let candidate =
        provenant_run::scratch_root(context.state_root.as_path(), attempt).join("tmp/candidate-0");
    let common = candidate.join("git-common");
    let binding = [
        format!("GIT_DIR={}", common.display()),
        format!("GIT_COMMON_DIR={}", common.display()),
        format!("GIT_WORK_TREE={}", worktree.display()),
        format!(
            "GIT_OBJECT_DIRECTORY={}",
            candidate.join("git-objects").display()
        ),
        format!(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES={}",
            rig.project.join(".git/objects").display()
        ),
        "GIT_AUTHOR_NAME=Lane".to_owned(),
        "GIT_AUTHOR_EMAIL=lane@example.invalid".to_owned(),
        "GIT_COMMITTER_NAME=Lane".to_owned(),
        "GIT_COMMITTER_EMAIL=lane@example.invalid".to_owned(),
    ];
    let mut argv: Vec<std::ffi::OsString> = binding.iter().map(Into::into).collect();
    argv.push(git.into_os_string());
    argv.extend(["-C".into(), worktree.into()]);
    argv.extend(args.iter().map(std::ffi::OsString::from));
    let output = rig.execute_os(Path::new("/usr/bin/env"), &argv, None)?;
    assert_eq!(
        code(&output),
        0,
        "lane git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    Ok(String::from_utf8(output.stdout.bytes)?.trim().to_owned())
}

/// Crash only this fixture guardian after durable exit, before settlement
/// publishes the terminal record and Git-import receipt.
struct FixtureHolder<'a>(&'a dyn provenant_supervisor::Holder);
impl provenant_supervisor::Holder for FixtureHolder<'_> {
    fn admit(
        &self,
        context: &[u8],
        attempt: &provenant_os::fs::Directory,
    ) -> provenant_supervisor::custody::Result<()> {
        self.0.admit(context, attempt)
    }
    // Every defaulted method must forward: a swallowed `outcome` leaves the
    // record non-terminal, so the wrapped `terminal` refuses and settlement
    // retries until the test times out.
    fn provider_exited(
        &self,
        context: &[u8],
        reason: Option<provenant_supervisor::machine::StopReason>,
    ) -> provenant_supervisor::custody::Result<()> {
        self.0.provider_exited(context, reason)
    }
    fn budget_warning(
        &self,
        context: &[u8],
        tokens: u64,
        budget: u64,
    ) -> provenant_supervisor::custody::Result<()> {
        self.0.budget_warning(context, tokens, budget)
    }
    fn budget_clean_point(&self, context: &[u8]) -> provenant_supervisor::custody::Result<bool> {
        self.0.budget_clean_point(context)
    }
    fn budget_crossed(
        &self,
        context: &[u8],
        tokens: u64,
        budget: u64,
    ) -> provenant_supervisor::custody::Result<()> {
        self.0.budget_crossed(context, tokens, budget)
    }
    fn outcome(
        &self,
        context: &[u8],
        attempt: &provenant_os::fs::Directory,
        exit: &provenant_supervisor::custody::ExitObservation,
        recovery: Option<&provenant_supervisor::custody::Recovery>,
    ) -> provenant_supervisor::custody::Result<()> {
        let parsed: provenant_run::HolderContext = serde_json::from_slice(context)
            .map_err(|_| provenant_supervisor::custody::CustodyError::InvalidRecord)?;
        // Crash at the settlement handoff, not in `terminal`: `outcome` is where
        // the terminal record and the `git_import=Done` receipt are published.
        // Crashing there leaves the attempt non-terminal with an unstarted
        // import, which is the state reconciliation must judge.
        if recovery.is_some()
            && parsed
                .roots
                .checkout
                .join(".fixture-crash-before-settlement")
                .exists()
        {
            std::process::exit(70);
        }
        self.0.outcome(context, attempt, exit, recovery)
    }
    fn terminal(
        &self,
        context: &[u8],
        attempt: &provenant_os::fs::Directory,
        exit: &provenant_supervisor::custody::ExitObservation,
        recovery: &provenant_supervisor::custody::Recovery,
    ) -> provenant_supervisor::custody::Result<()> {
        self.0.terminal(context, attempt, exit, recovery)
    }
}

pub(super) fn writer_process_cleanup(
    context: &provenant_run::ExecutionContext,
) -> provenant_supervisor::fixture::ProcessCleanupGuard {
    // Guardian records live under the state root, alongside worktree metadata and attempt state.
    provenant_supervisor::fixture::ProcessCleanupGuard::new(context.state_root.as_path())
}

pub(super) fn start_writer(
    store: &provenant_run::RunStore,
    attempt: provenant_core::AttemptId,
    provider: &dyn provenant_run::Providers,
    holder: &dyn Fn(&provenant_run::AttemptRecord) -> provenant_run::Result<Vec<u8>>,
    call: &provenant_run::Request<'_>,
) -> Result<Vec<provenant_run::Started>> {
    Ok(store.start_with_writer_lease(
        attempt,
        provider,
        &|record, _| holder(record),
        &|directory, scope, binding| {
            provenant_supervisor::fixture::acquire_writer_with_binding(
                directory,
                scope,
                binding,
                call.lock_budget(),
                call.cancel,
                call.clock,
            )
        },
        None,
        call,
    )?)
}

pub(super) fn writer_context(
    rig: &TestRig,
) -> Result<(provenant_core::Roots, provenant_run::ExecutionContext)> {
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let location = provenant_config::ProjectLocation::new(rig.project.join(".git"))?;
    let binding = provenant_config::bind_project(&roots, location)?;
    let context = provenant_run::ExecutionContext {
        state_root: roots.state.clone(),
        project_id: binding.project_id(),
        actor_id: provenant_core::ActorId::from_bytes([62; 16]),
        read_prompts: true,
    };
    Ok((roots, context))
}

/// CLI targets resolve through a graph's checkpoint. Record graph `graph` with
/// one read-only node `node` whose first attempt is `attempt` on this host, so
/// `graph/node` names an attempt the fixture dispatched directly.
pub(super) fn seed_graph_checkpoint(
    rig: &TestRig,
    context: &provenant_run::ExecutionContext,
    graph: &str,
    node: &str,
    attempt: provenant_core::AttemptId,
) -> Result {
    use provenant_core::{CancelToken, WaitBudget};
    use provenant_fabric_runtime::graph::{
        AccessMode, AttemptKey, AttemptObservation, AttemptOwner, FileJournal, GraphDocument,
        GraphExecution, GraphRoute, NodeInput, Replay,
    };
    struct Pending(String, String);
    impl AttemptOwner for Pending {
        type Error = std::io::Error;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            self.0.clone()
        }
        fn observe_or_start(
            &mut self,
            _key: &AttemptKey,
            _node: NodeInput<'_>,
            _route: &GraphRoute,
            _access: AccessMode,
            _worktree: Option<&str>,
            _replay: Replay<'_>,
        ) -> std::io::Result<AttemptObservation> {
            Ok(AttemptObservation::Pending {
                attempt_ref: Some(self.1.clone()),
            })
        }
    }
    let (roots, _) = writer_context(rig)?;
    let host = provenant_cli::fabric::Context::open(roots, &rig.home, &rig.project)?
        .identity
        .host;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 30)?;
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version":1,"graph_id":graph,
        "nodes":[{"id":node,"access":"read_only","prompt":"fixture","route":{"alias":"senior"}}]
    }))?;
    let mut journal = FileJournal::open(
        &context.state_root,
        context.project_id,
        graph,
        budget,
        &cancel,
        &clock,
    )?;
    journal.bind(GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: rig.project.clone(),
        document: document.clone(),
    })?;
    provenant_fabric_runtime::graph::advance_with_budget(
        &document,
        &mut Pending(context.actor_id.to_string(), format!("{host}/{attempt}")),
        &mut journal,
        &Default::default(),
        &Default::default(),
    )?;
    Ok(())
}

fn writer_call<'a>(
    clock: &'a provenant_os::clock::SystemClock,
    cancel: &'a provenant_core::CancelToken,
) -> Result<provenant_run::Request<'a>> {
    Ok(provenant_run::Request { clock, cancel })
}

pub(super) fn open_writer_store(
    context: &provenant_run::ExecutionContext,
) -> Result<provenant_run::RunStore> {
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    let mut store = provenant_run::RunStore::open(context, &call)?;
    store.set_admission_policy(provenant_run::AdmissionPolicy {
        startup_spacing_ms: 0,
        read_only_spacing_ms: 0,
        ..Default::default()
    });
    Ok(store)
}

pub(super) fn writer_run(
    writer: provenant_run::WriterRequest,
    operation: &str,
    seed: u8,
    prompt: &str,
) -> Result<provenant_run::PreparedRun> {
    let attempt = provenant_core::AttemptId::from_bytes([seed.wrapping_add(1); 16]);
    let prompt_digest = provenant_records::CanonicalV1::file_digest(prompt.as_bytes());
    let clock = provenant_os::clock::SystemClock::new();
    Ok(provenant_run::PreparedRun {
        attempt_id: attempt,
        operation_id: provenant_core::OperationId::parse(operation)?,
        request: provenant_run::CanonicalRequest {
            extra: Default::default(),
            chair: None,
            fresh_continuation: None,
            schema_version: 1,
            task: provenant_run::TaskRequest {
                limit_extensions: Default::default(),
                context: Some(provenant_run::WorkContext {
                    graph_id: Some(format!("lane-{attempt}")),
                    node_id: Some("writer".into()),
                    attempt: Some(1),
                    ..Default::default()
                }),
                extra: Default::default(),
                build_heavy: false,
                title: None,
                base: None,
                fixture: None,
                head: None,
                source_head: None,
                base_ref: None,
                account: None,
                profile: provenant_run::HarnessProfile::default(),
                prompt_digest,
                route: provenant_run::RequestedRoute::Model {
                    required_family: None,
                    extra: Default::default(),
                    provider: "claude".into(),
                    model: "claude/test-model".into(),
                    effort: None,
                },
                authority_digest: provenant_core::Digest::from_bytes([seed; 32]),
                writer: Some(writer),
                provider_timeout_seconds: 20,
                delivery_id: None,
                deliver: None,
                access: Default::default(),
            },
            parent: None,
            lane_depth: Some(1),
            parent_attempt: None,
        },
        prompt: prompt.into(),
        created_at: clock.wall_now()?,
    })
}

pub(super) struct WriterProvider {
    pub(super) state: PathBuf,
    /// The store the fixture lane declares its result to.
    pub(super) context: provenant_run::ExecutionContext,
    pub(super) home: PathBuf,
    pub(super) project: provenant_core::ProjectId,
    pub(super) mode: &'static str,
}
impl provenant_run::Providers for WriterProvider {
    fn prepare(
        &self,
        task: &provenant_run::TaskRequest,
        _prompt: &str,
        paths: &provenant_run::LaunchPaths,
        resume: Option<&provenant_run::AttemptRecord>,
    ) -> std::result::Result<provenant_run::PreparedLaunch, Box<provenant_run::PrepareRefusal>>
    {
        (|| -> std::result::Result<provenant_run::PreparedLaunch, Box<dyn std::error::Error>> {
            if resume.is_some() {
                return Err("writer fixture does not resume".into());
            }
            // The declaration journal is the only handoff channel. This driver
            // serves no lane relay, so the fixture's done declaration is
            // appended for the lane through the same host-bound journal call
            // the relay makes; settlement reads it as a real lane's.
            open_writer_store(&self.context)
                .map_err(|error| error.to_string())?
                .declare(
                    paths.attempt_id,
                    &provenant_records::declaration::DeclarationInput {
                        request_id: "writer-fixture".into(),
                        payload: serde_json::json!({
                            "schema_version": 2,
                            "status": "done",
                            "remaining": [],
                            "decisions": [],
                            "verify": [],
                            "note": "writer fixture",
                        }),
                    },
                    &provenant_records::declaration::DeclarationLimit::shipped(),
                )
                .map_err(|error| error.to_string())?;
            let request = task.writer.as_ref().ok_or("writer request missing")?;
            let writer = provenant_run::prepare_writer(request, &self.state, self.project)
                .map_err(|error| error.to_string())?;
            let git = provenant_os::git::git_executable().ok_or("git")?;
            if let Some(source) = &task.source_head {
                writer
                    .require_continuation_source(
                        &git,
                        source.parse().map_err(|_| "source")?,
                        task.head
                            .as_deref()
                            .ok_or("predecessor")?
                            .parse()
                            .map_err(|_| "head")?,
                        &provenant_records::policy::Policy::default(),
                    )
                    .map_err(|error| error.to_string())?;
            } else if let Some(head) = &task.head {
                writer
                    .require_source(
                        head.parse().map_err(|_| "head")?,
                        &provenant_records::policy::Policy::default(),
                    )
                    .map_err(|error| error.to_string())?;
            }
            let executable =
                fs::canonicalize(std::env::current_exe().map_err(|error| error.to_string())?)
                    .map_err(|error| error.to_string())?;
            let argv = vec![
                executable.clone().into_os_string(),
                OsString::from("--writer-provider"),
                OsString::from(self.mode),
                writer.worktree.path().as_os_str().to_owned(),
            ];
            // Production lists every other checkout of the repository; the primary
            // subtree covers each sibling here.
            let primary = writer
                .worktree
                .path()
                .parent()
                .and_then(Path::parent)
                .ok_or("fixture primary")?;
            let protected = [provenant_confinement::permissions::PathGrant {
                path: primary.to_owned(),
                scope: provenant_confinement::permissions::PathScope::Subtree,
            }];
            let plan = provenant_cli::run::writer_fixture_plan(
                self.project,
                writer.worktree.path(),
                &self.home,
                &self.state,
                &protected,
                paths,
                &writer,
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            )?;
            let login = self.home.join(".fixture-login");
            fs::write(&login, b"").map_err(|error| error.to_string())?;
            let profile = provenant_confinement::permissions::ProviderProfile {
                spec: provenant_confinement::permissions::ProviderProfileSpec {
                    authentication: vec![
                        provenant_confinement::permissions::AuthenticationProfile {
                            keychain: None,
                            mechanism: "login".into(),
                            // A placeholder stands in for a login file; no live
                            // credential is read and this adds no write permission.
                            roots: vec![provenant_confinement::permissions::PathGrant {
                                path: login,
                                scope: provenant_confinement::permissions::PathScope::Exact,
                            }],
                            in_place_writes: Vec::new(),
                        },
                    ],
                    process_executables: vec![provenant_confinement::permissions::PathGrant {
                        path: executable,
                        scope: provenant_confinement::permissions::PathScope::Exact,
                    }],
                    ..Default::default()
                },
                observations: writer_observations(),
            };
            let route = fixture_route();
            Ok(provenant_run::PreparedLaunch {
                // Custody refuses a launch without a wall-clock deadline, so
                // the fixture carries the task's allowance as production does.
                limits: provenant_records::LaneLimits {
                    deadline_seconds: Some(provenant_records::Limit::new(
                        task.provider_timeout_seconds,
                        provenant_records::Layer::Launch,
                        provenant_records::LimitStrength::Default,
                    )),
                    ..Default::default()
                },
                continuation_expectation: None,
                skipped_routes: Vec::new(),
                argv,
                environment: Vec::new(),
                stdin: Vec::new(),
                secret_input: None,
                cwd: writer.worktree.path().to_owned(),
                route,
                confinement: Some(provenant_run::LaunchConfinement {
                    plan,
                    profile,
                    writer: Some(writer),
                    home: self.home.clone(),
                    cargo_home: provenant_confinement::cargo::CargoHome::resolve(
                        &self.home,
                        |_| None,
                    )
                    .unwrap(),
                    state_root: self.state.clone(),
                    sandbox: provenant_confinement::run_config::SandboxMode::required(
                        true,
                        true,
                        provenant_records::Layer::Host,
                        None,
                    ),
                    backend: None,
                }),
                observed_head: None,
                repository: None,
            })
        })()
        .map_err(|error| {
            provenant_run::PrepareRefusal::boxed(
                provenant_records::run::CauseKind::LaunchHandoffRefused,
                error.to_string(),
            )
        })
    }

    fn decode(
        &self,
        route: &provenant_run::RouteRecord,
        stdout: &[u8],
        exit: &provenant_supervisor::custody::ExitObservation,
        provider_state: &std::path::Path,
    ) -> std::result::Result<provenant_run::Decoded, String> {
        let registry = provenant_cli::run::Registry::default();
        provenant_run::Providers::decode(&registry, route, stdout, exit, provider_state)
    }
}

fn fixture_route() -> provenant_run::RouteRecord {
    provenant_run::RouteRecord {
        provider: Some("claude".into()),
        model: Some("claude/test-model".into()),
        effort: None,
        account_label: None,
        ..Default::default()
    }
}

fn writer_observations() -> BTreeMap<
    provenant_confinement::permissions::FixtureOperation,
    provenant_confinement::permissions::FixtureOutcome,
> {
    use provenant_confinement::permissions::{
        FixtureOperation as Operation, FixtureOutcome as Outcome,
    };
    [
        (Operation::DeclaredRead, Outcome::Allowed),
        (Operation::UndeclaredRead, Outcome::Denied),
        (Operation::UndeclaredWrite, Outcome::Denied),
        (Operation::SecretRead, Outcome::Denied),
        (Operation::ProtectedWrite, Outcome::Denied),
        (Operation::OtherNetwork, Outcome::Denied),
        (Operation::RuntimeRead, Outcome::Allowed),
        (Operation::AuthenticationRead, Outcome::Allowed),
        (Operation::ProtectedInstructionRead, Outcome::Allowed),
        (Operation::DeclaredProcessExec, Outcome::Allowed),
        (Operation::UndeclaredProcessExec, Outcome::Denied),
        (Operation::ProcessFork, Outcome::Denied),
        (Operation::WorktreeWrite, Outcome::Allowed),
        (Operation::GitIndexWrite, Outcome::Allowed),
        (Operation::GitHeadWrite, Outcome::Denied),
        (Operation::GitObjectsWrite, Outcome::Denied),
        (Operation::SelectedRefWrite, Outcome::Denied),
        (Operation::GitConfigWrite, Outcome::Denied),
        (Operation::OtherRefWrite, Outcome::Denied),
    ]
    .into()
}

pub(super) fn holder_context<'a>(
    rig: &'a TestRig,
    roots: &'a provenant_core::Roots,
    context: &'a provenant_run::ExecutionContext,
) -> impl Fn(&provenant_run::AttemptRecord) -> provenant_run::Result<Vec<u8>> + 'a {
    let seed = provenant_run::RootSeed {
        home: rig.home.clone(),
        checkout: rig.project.clone(),
        state_root: roots.state.as_path().to_owned(),
    };
    move |attempt| {
        provenant_run::HolderContext {
            schema_version: 1,
            roots: seed.clone(),
            project_id: attempt.project_id,
            actor_id: context.actor_id,
            attempt_id: attempt.attempt_id,
            host_delivery: None,
            launch: None,
            sealed: None,
        }
        .encode()
    }
}

pub(super) fn await_terminal(
    store: &provenant_run::RunStore,
    attempt: provenant_core::AttemptId,
    call: &provenant_run::Request<'_>,
) -> Result<provenant_run::AttemptRecord> {
    let mut result = None;
    // A third import is eligible after the five- and thirty-second backoffs.
    if provenant_test_support::wait_for(
        "writer terminal state",
        Duration::from_secs(60),
        || {
            let poll = provenant_run::Request {
                clock: call.clock,
                cancel: call.cancel,
            };
            match store.record(attempt, &poll) {
                Ok(record)
                    if matches!(record.state, provenant_run::AttemptState::Terminal { .. }) =>
                {
                    result = Some(Ok(record));
                    true
                }
                Ok(_) => false,
                Err(error) => {
                    result = Some(Err(error));
                    true
                }
            }
        },
        |done| *done,
    )
    .is_err()
    {
        let poll = provenant_run::Request {
            clock: call.clock,
            cancel: call.cancel,
        };
        let temporary = store.temporary_path(attempt, &poll)?;
        let directory = temporary.parent().ok_or("attempt directory")?;
        let progress = fs::read_to_string(directory.join("settlement-progress.json"))
            .unwrap_or_else(|error| error.to_string());
        let record = store.record(attempt, &poll)?;
        let waits = store.lane_waits_with_resources(
            std::slice::from_ref(&record),
            &poll,
            &FixtureResources,
        );
        let observations = store.admission_observations(&record, &poll, &FixtureResources);
        return Err(format!(
            "writer attempt did not reach terminal state: {:?}; admission: {waits:?}; current admission observations: {observations:?}; settlement: {progress}",
            record.state
        )
        .into());
    }
    Ok(result.expect("wait returned on terminal state or error")?)
}

fn assert_terminal_outcome(
    record: &provenant_run::AttemptRecord,
    expected: provenant_run::Outcome,
) -> Result {
    let provenant_run::AttemptState::Terminal { outcome, .. } = &record.state else {
        return Err("writer attempt was not terminal".into());
    };
    assert_eq!(*outcome, expected, "{:?}", record.state);
    Ok(())
}

/// Terminal publication precedes the guardian's release of the reservation. The
/// guardian notices a holder's exit by event, a missed event falls back to the
/// fast census cadence, and retained custody — the state with this release
/// outstanding — keeps the five-second cadence throughout. Twenty seconds
/// therefore bounds several backstops plus cleanup, not a pause: the wait
/// returns the moment the reservation list is empty.
const WRITER_RELEASE_BOUND: Duration = Duration::from_secs(20);

pub(super) fn wait_for_writer_release(store: &provenant_run::RunStore) -> Result {
    let observed = provenant_test_support::wait_for(
        "writer reservation release",
        WRITER_RELEASE_BOUND,
        || store.writer_fences(),
        |fences| fences.as_ref().map_or(true, Vec::is_empty),
    )
    .map_err(|error| {
        format!("writer reservation was not released after terminal publication: {error}")
    })?;
    observed?;
    Ok(())
}

struct ReleaseOnDrop(PathBuf);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, b"release");
    }
}

/// Test-only child entry point. The parent launch test invokes the same binary
/// under the real supervisor and confinement plan; production builds have no
/// route to this fixture.
pub(crate) fn provider(args: &[OsString]) -> Result {
    if args.first().map(OsString::as_os_str) != Some(std::ffi::OsStr::new("--writer-provider")) {
        return Err("writer provider fixture switch missing".into());
    }
    let mode = args
        .get(1)
        .and_then(|value| value.to_str())
        .ok_or("writer provider fixture mode missing")?;
    let worktree = args
        .get(2)
        .map(PathBuf::from)
        .ok_or("writer provider worktree missing")?;
    match mode {
        "edit" => {}
        "instruction-edit" => {
            // A different size from the baseline: Git can miss a same-size
            // edit made within the checkout's timestamp granularity.
            fs::write(worktree.join("AGENTS.md"), b"writer instructions, edited\n")?;
        }
        "control" => {
            for name in [
                "nested/AGENTS.md",
                ".claude/settings.json",
                ".github/workflows/check.yml",
            ] {
                fs::write(worktree.join(name), b"changed control")?;
            }
        }
        "negative" => {
            let primary = worktree
                .parent()
                .and_then(Path::parent)
                .ok_or("fixture primary")?;
            for target in [
                primary.join("negative-write"),
                primary.join(".worktrees/sibling/negative-write"),
                worktree.join("escape/negative-write"),
                primary.join(".git/config"),
                primary.join(".git/hooks/negative-hook"),
            ] {
                let error = fs::write(&target, b"forbidden").err().ok_or_else(|| {
                    format!("write escaped production plan: {}", target.display())
                })?;
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "{}: {error}",
                    target.display()
                );
            }
        }
        "hold" => {
            let ready = worktree.join(".writer-fixture-ready");
            let release = worktree.join(".writer-fixture-release");
            fs::write(&ready, b"ready")?;
            provenant_test_support::wait_for(
                "writer fixture release",
                Duration::from_secs(10),
                || release.exists(),
                |released| *released,
            )?;
        }
        _ => return Err("unknown writer provider fixture mode".into()),
    }
    fs::write(worktree.join("writer-edited"), "writer fixture completed")?;
    // The handoff is declared through the journal in `prepare`; the answer
    // only states the result, and the assistant message repeats it so the
    // decoder ties the answering model to the final result.
    let answer = "writer fixture completed\n```handoff\n{\"schema_version\":2,\"status\":\"done\",\"remaining\":[],\"decisions\":[],\"verify\":[],\"note\":\"writer fixture\"}\n```";
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    for event in [
        serde_json::json!({"type":"system","subtype":"init","session_id":"writer-fixture-session"}),
        serde_json::json!({"type":"assistant","message":{"model":"test-model","role":"assistant","content":[{"type":"text","text":answer}]},"session_id":"writer-fixture-session"}),
        serde_json::json!({"type":"result","session_id":"writer-fixture-session","subtype":"success","is_error":false,"result":answer}),
    ] {
        serde_json::to_writer(&mut output, &event)?;
        output.write_all(b"\n")?;
    }
    Ok(())
}

pub(super) fn json(output: &ExecOutcome) -> Result<Value> {
    // Streaming commands emit event records before the final envelope.
    serde_json::Deserializer::from_slice(&output.stdout.bytes)
        .into_iter::<Value>()
        .collect::<serde_json::Result<Vec<_>>>()?
        .pop()
        .ok_or_else(|| "command emitted no JSON result".into())
}

pub(super) fn ok(rig: &TestRig, args: &[&str]) -> Result<Value> {
    let output = command(rig, args)?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stdout.bytes)
    );
    let value = json(&output)?;
    assert_eq!(value["status"], "ok");
    Ok(value)
}

/// Create the lane cache a release before #3802 left behind. GC tests use it
/// to prove those directories still retire; no launch creates one now.
fn prepare_lane_cache(rig: &TestRig, path: &Path, _branch: &str) -> Result<PathBuf> {
    use provenant_confinement::{
        repo::verify_worktree,
        utility::{UtilityBudget, UtilityRuntime},
    };
    use provenant_os::exec::SystemExecutor;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let runtime = UtilityRuntime::new(
        fs::canonicalize(provenant_os::git::git_executable().ok_or("Git executable unavailable")?)?,
        rig.state.join("utility-home"),
        &rig.state,
    )?;
    let executor = SystemExecutor::new(1)?;
    let repo = runtime.open_repo(
        &executor,
        &rig.project,
        UtilityBudget::bounded(Duration::from_secs(5))?,
        &provenant_core::CancelToken::new(),
    )?;
    let worktree = verify_worktree(&repo, path)?;
    provenant_confinement::worktrees::acquire_worktree_subject(worktree.repo())?;
    let cache =
        provenant_confinement::permissions::worktree_cargo_cache_path(&rig.home, &worktree)?;
    fs::create_dir_all(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    let metadata = fs::metadata(path)?;
    let mut marker = b"provenant-lane-cargo-owner-v2\n".to_vec();
    marker.extend_from_slice(&metadata.dev().to_le_bytes());
    marker.extend_from_slice(&metadata.ino().to_le_bytes());
    marker.extend_from_slice(path.as_os_str().as_encoded_bytes());
    fs::write(cache.join(".provenant-worktree-owner"), marker)?;
    fs::write(
        cache.join(provenant_confinement::cache::CACHE_DIRECTORY_TAG),
        provenant_confinement::cache::CACHE_DIRECTORY_TAG_CONTENT,
    )?;
    fs::write(cache.join("artifact"), b"legacy lane build output")?;
    Ok(cache)
}

fn is_fenced(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        error.downcast_ref::<provenant_supervisor::custody::CustodyError>(),
        Some(provenant_supervisor::custody::CustodyError::Fenced)
    )
}

fn branch_commit(rig: &TestRig, branch: &str) -> Result<std::path::PathBuf> {
    ok(rig, &["worktree", "create", branch, "--json"])?;
    let path = rig.project.join(".worktrees").join(branch);
    fs::write(path.join(branch), branch)?;
    let text = path.to_str().ok_or("non-text fixture path")?;
    git(rig, &["-C", text, "add", branch])?;
    git(rig, &["-C", text, "commit", "-qm", branch])?;
    Ok(path)
}

fn has_branch(rig: &TestRig, name: &str) -> Result<bool> {
    let reference = format!("refs/heads/{name}");
    Ok(!git(rig, &["for-each-ref", reference.as_str()])?.is_empty())
}

// Existing state for a sibling does not change Git membership.

fn git_worktree_dispatch_is_accepted(register_sibling: bool) -> Result {
    let rig = repository()?;
    if register_sibling {
        ok(
            &rig,
            &["worktree", "create", "managed", "--base", "HEAD", "--json"],
        )?;
    }
    git(
        &rig,
        &["worktree", "add", "-qb", "foreign", ".worktrees/foreign"],
    )?;
    let (_, context) = writer_context(&rig)?;
    let request = provenant_run::resolve_writer(
        context.state_root.as_path(),
        &rig.project,
        Path::new(".worktrees/foreign"),
    )?;
    provenant_run::prepare_writer(&request, context.state_root.as_path(), context.project_id)?;

    Ok(())
}

// Git membership makes a recreated tree dispatchable without adoption.

fn escaping_branch_is_invalid_and_writes_no_checkout_outside_worktree_root() -> Result {
    let rig = repository()?;
    let output = rig.command(&["worktree", "create", "../escape", "--json"])?;
    assert_eq!(code(&output), 2);
    assert_eq!(json(&output)?["status"], "invalid");
    assert!(!rig.project.join("escape").exists());
    assert!(!rig.root.join("escape").exists());
    assert!(!rig.project.join(".worktrees").exists());
    assert_eq!(git(&rig, &["branch", "--format=%(refname:short)"])?, "main");
    rig.assert_v1_root_untouched()
}

#[cfg(target_os = "macos")]
fn clone_rust_toolchain(rig: &TestRig, home: &Path) -> Result {
    // Build-time rustup identity locates tools only. The child HOME and all
    // mutable state stay in the rig. APFS clones avoid a toolchain-size copy.
    let rustup = option_env!("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| option_env!("HOME").map(|home| PathBuf::from(home).join(".rustup")))
        .ok_or("build-time Rust home")?;
    let toolchain = option_env!("RUSTUP_TOOLCHAIN").ok_or("build-time Rust toolchain")?;
    let source = rustup.join("toolchains").join(toolchain);
    let target = home.join(".rustup/toolchains/fixture");
    let output = rig.execute_os(
        Path::new("/bin/cp"),
        &[
            "-cR".into(),
            source.into_os_string(),
            target.clone().into_os_string(),
        ],
        None,
    )?;
    assert_eq!(
        code(&output),
        0,
        "toolchain clone: {}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    for tool in ["cargo", "rustc", "rustdoc"] {
        std::os::unix::fs::symlink(
            target.join("bin").join(tool),
            home.join(".cargo/bin").join(tool),
        )?;
    }
    // Cargo finds subcommands on PATH. Install only the selected executable
    // into the isolated fixture home, leaving host Cargo state untouched.
    if let Some(nextest) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("cargo-nextest"))
            .find(|path| path.is_file())
    }) {
        rig.copy_executable(&nextest, &home.join(".cargo/bin/cargo-nextest"))?;
    }
    Ok(())
}

/// The credential process boundary returns synthetic bytes and runs nothing.
struct FixtureCredential;
impl Executor for FixtureCredential {
    fn execute(
        &self,
        options: provenant_os::exec::ExecOptions<'_>,
    ) -> std::result::Result<ExecOutcome, provenant_os::exec::ExecError> {
        // `auth status` answers the identity check; anything else reads the credential.
        let bytes: &[u8] = if options.argv.iter().any(|arg| arg == "status") {
            br#"{"loggedIn":true,"email":"fixture@example.test"}"#
        } else {
            br#"{"claudeAiOauth":{"accessToken":"fixture-token","expiresAt":4000000000000}}"#
        };
        Ok(ExecOutcome {
            termination: provenant_os::exec::Termination::Exit(0),
            stdout: provenant_os::exec::CapturedStream {
                bytes: bytes.to_vec(),
                ..Default::default()
            },
            stderr: Default::default(),
            timed_out: false,
            drain_truncated: false,
            overflow_stopped: false,
            cancelled: false,
            elapsed_micros: 0,
        })
    }
}

// Confinement startup runs Provenant from inside the lane. Identity is a read
// of the host's state, so it fails if the profile withholds the Fabric reads.
fn assert_lane_identity(stdout: &[u8]) -> Result {
    let line = stdout
        .split(|byte| *byte == b'\n')
        .find(|line| line.first() == Some(&b'{'))
        .ok_or("lane identity output")?;
    let reply: Value = serde_json::from_slice(line)?;
    assert!(reply["data"]["host"].is_string(), "{reply}");
    Ok(())
}

fn age_gc_output(path: &Path) -> Result {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            age_gc_output(&entry?.path())?;
        }
    }
    fs::File::open(path)?.set_modified(std::time::UNIX_EPOCH)?;
    Ok(())
}

// The dispatch preparation cancellation regression is covered through the
// graph front door in `graph_cases`.

#[cfg(test)]
mod predicate_tests {
    #[test]
    fn nextest_missing_tool_is_reported_when_required() -> super::Result {
        use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cargo = root.join("cargo");
        std::fs::write(&cargo, "#!/bin/sh\n[ \"$FIXTURE_NEXTEST\" = 1 ]\n")?;
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o700))?;
        let executor = SystemExecutor::new(1)?;
        for (available, required, expected) in
            [(false, false, 0), (false, true, 15), (true, true, 0)]
        {
            let env = [
                ("PATH".into(), root.as_os_str().to_owned()),
                ("TMPDIR".into(), root.as_os_str().to_owned()),
                (
                    "FIXTURE_NEXTEST".into(),
                    if available { "1" } else { "0" }.into(),
                ),
                (
                    "PROVENANT_LANE_TOOLS_REQUIRED".into(),
                    if required { "1" } else { "0" }.into(),
                ),
            ];
            let argv = [
                "/bin/sh".into(),
                "-c".into(),
                super::LANE_NEXTEST_PROBE.into(),
            ];
            let mut options = ExecOptions::new(&argv, &root, super::Duration::from_secs(3));
            options.env = Some(&env);
            options.stdout = StreamPolicy::Capture { limit: 4096 };
            options.stderr = StreamPolicy::Capture { limit: 4096 };
            let output = executor.execute(options)?;
            assert_eq!(super::code(&output), expected);
            let stdout = String::from_utf8_lossy(&output.stdout.bytes);
            let stderr = String::from_utf8_lossy(&output.stderr.bytes);
            assert_eq!(stdout.contains("lane-nextest: PASS"), available);
            if !available {
                assert!(stderr.contains("cargo-nextest unavailable"), "{stderr}");
            }
        }
        Ok(())
    }

    #[test]
    fn lane_tool_prerequisite_uses_injected_path_and_required_control() -> super::Result {
        use provenant_os::exec::{ExecOptions, Executor, SystemExecutor};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let executor = SystemExecutor::new(1)?;
        for tools in [&[][..], &["node"][..], &["pnpm"][..], &["node", "pnpm"][..]] {
            let bin = root.join(format!("tools-{}", tools.join("-")));
            std::fs::create_dir(&bin)?;
            for name in tools {
                let path = bin.join(name);
                std::fs::write(&path, "#!/bin/sh\nexit 0\n")?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            }
            for required in [None, Some("0"), Some("1")] {
                let mut env = vec![
                    ("PATH".into(), bin.as_os_str().to_owned()),
                    ("TMPDIR".into(), root.as_os_str().to_owned()),
                ];
                if let Some(value) = required {
                    env.push(("PROVENANT_LANE_TOOLS_REQUIRED".into(), value.into()));
                }
                let argv = [
                    "/bin/sh".into(),
                    "-ec".into(),
                    super::LANE_NODE_PNPM_PROBE.into(),
                ];
                let mut options = ExecOptions::new(&argv, &root, super::Duration::from_secs(3));
                options.env = Some(&env);
                options.stdout = provenant_os::exec::StreamPolicy::Capture { limit: 4096 };
                options.stderr = provenant_os::exec::StreamPolicy::Capture { limit: 4096 };
                let output = executor.execute(options)?;
                let available = tools.len() == 2;
                assert_eq!(
                    super::code(&output),
                    if !available && required == Some("1") {
                        15
                    } else {
                        0
                    }
                );
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout.bytes)
                        .contains("lane-node-pnpm-compat: PASS"),
                    available
                );
                if !available && required != Some("1") {
                    assert!(String::from_utf8_lossy(&output.stderr.bytes).contains("SKIP #1:"));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn only_the_narrowest_probe_capable_claude_case_runs_the_native_shell_probe() {
        assert!(super::native_shell_probe_case("claude", true, false));
        assert!(!super::native_shell_probe_case("claude", false, false));
        assert!(!super::native_shell_probe_case("claude", true, true));
        assert!(!super::native_shell_probe_case("codex", true, false));
        assert!(!super::native_shell_probe_case("codex", true, true));
    }
}
