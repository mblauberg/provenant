//! `retire` — delete a graph's durable files or fence a project out of scheduling.
//!
//! A graph's checkpoint, prompt blobs, event log and markers are deleted under
//! its graph lock, so an interrupted delete leaves the reserved name and the
//! unreferenced-artifact pass can finish it. A project keeps its registration
//! and settings and gains a disposition fence; `provenant adopt project:ID`
//! removes that fence.

use crate::commands::{Call, Domain, Verb};
use provenant_cli::Command;
use provenant_core::Clock;
use provenant_core::WaitBudget;
use provenant_core::consumer_env::Stability;
use provenant_records::{CommandError, CommandResult, Outcome};
use std::path::Path;

pub static DOMAIN: Domain = Domain {
    name: "retire",
    verbs: &[Verb {
        path: &["retire"],
        stability: Stability::Evolving,
        run,
    }],
};

fn run(inv: &Call) -> Result<Outcome, CommandError> {
    let globals = inv.globals;
    let command = inv.command.clone();
    let status = match command {
        Command::Retire(args) => {
            let action = || -> Result<(String, serde_json::Value), Box<dyn std::error::Error>> {
                let (kind, id) = args
                    .subject
                    .split_once(':')
                    .ok_or("expected graph:ID or project:ID")?;
                let resolved = crate::roots::resolve(
                    globals,
                    crate::roots::Workspace::Project,
                    crate::roots::Product::Required,
                )?;
                let context = provenant_cli::fabric::Context::open(
                    resolved.roots.clone(),
                    &resolved.home,
                    &resolved.project,
                )?;
                let project = context.identity.project;
                let timeout_seconds = inv
                    .common
                    .as_ref()
                    .map_or(5, |common| common.deadline.as_secs());
                match kind {
                    "graph" => {
                        let removed =
                            delete_graph(&resolved.roots.state, project, id, timeout_seconds)?;
                        Ok((
                            format!("retired graph {id}\n"),
                            serde_json::json!({
                                "kind": "graph",
                                "id": id,
                                "removed": removed,
                            }),
                        ))
                    }
                    "project" => {
                        let target = match provenant_core::ProjectId::parse(id) {
                            Ok(project) => project,
                            Err(_) => provenant_config::project_id_for_path(Path::new(id))
                                .ok_or_else(|| {
                                    "project is neither a ProjectId nor a checkout path".to_owned()
                                })?,
                        };
                        let fenced = provenant_config::fence_project(&resolved.roots, target)?;
                        Ok((
                            format!("retired project {target} (fenced={fenced})\n"),
                            serde_json::json!({
                                "kind": "project",
                                "id": target.to_string(),
                                "fenced": fenced,
                            }),
                        ))
                    }
                    _ => Err("expected graph:ID or project:ID".into()),
                }
            };
            match action() {
                Ok((human, data)) => crate::emit(
                    &CommandResult::new("retire", Outcome::Ok, data),
                    globals,
                    &human,
                    true,
                ),
                Err(error) => crate::fail(
                    "retire",
                    Outcome::Error,
                    "RETIRE",
                    &error.to_string(),
                    provenant_records::command_result::NextStep::condition(
                        "resolve the reported condition, then rerun the command",
                    ),
                    globals,
                ),
            }
        }
        _ => return crate::commands::mismatched(),
    };
    crate::commands::rendered(status)
}

/// Delete a graph's durable files under the graph lock. The graph name stays
/// reserved so its identity is never reused.
fn delete_graph(
    state: &provenant_core::StateRoot,
    project: provenant_core::ProjectId,
    id: &str,
    timeout_seconds: u64,
) -> Result<bool, Box<dyn std::error::Error>> {
    let clock = provenant_os::clock::SystemClock::new();
    let budget = WaitBudget::cli(clock.mono_now(), timeout_seconds)?;
    let cancel = provenant_core::CancelToken::new();
    provenant_fabric_runtime::graph::FileJournal::delete(
        state,
        project,
        id,
        budget,
        &cancel,
        &clock,
        |_| Ok(()),
    )
}
