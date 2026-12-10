//! `gc` — collect lane caches, ignored output, merged worktrees and captures.
use crate::commands::{Call, Domain, Verb};
use provenant_cli::Command;
use provenant_core::consumer_env::Stability;
use provenant_records::{CommandError, Outcome};

pub static DOMAIN: Domain = Domain {
    name: "gc",
    verbs: &[Verb {
        path: &["gc"],
        stability: Stability::Evolving,
        run,
    }],
};

fn run(inv: &Call) -> Result<Outcome, CommandError> {
    let globals = inv.globals;
    let process = inv.process;
    let command = inv.command.clone();
    let status = match command {
        Command::Gc(command) => {
            if command.apply {
                // Reclaiming space is deferrable; lanes and builds are not. A
                // host that refuses still collects at its usual priority.
                let _ = provenant_os::exec::give_way();
            }
            crate::worktrees::run_gc(command, globals, process.workers())
        }
        _ => return crate::commands::mismatched(),
    };
    crate::commands::rendered(status)
}
