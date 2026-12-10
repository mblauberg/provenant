//! A handle launch runs in its own process.
//!
//! Binding a worktree, building a source view and preparing a provider take from
//! seconds to minutes. A caller that asked for a handle should neither wait for
//! that nor, by dying, interrupt it. The command passes its input to a detached
//! worker, which runs the ordinary launch path. The worker's one receipt is the
//! launch's own result when it finishes quickly, and otherwise the saved graph.
//! Spec: docs/specs/run-launch.md#handle-launches
use crate::graph_interface;
use provenant_cli::Globals;
use provenant_confinement::worktrees::{self, WorkerObserver};
use provenant_core::CancelToken;
use provenant_fabric_runtime::graph::{FileJournal, GraphCheckpoint, GraphDocument};
use provenant_records::{CommandError, CommandResult, Outcome, warning::warn};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Duration;

/// How long a saved launch may take to finish before its handle is returned. Most
/// launch refusals arrive within it, so a caller usually still reads them here.
const SETTLE_MICROS: u64 = 5_000_000;
/// A receipt carries one graph's checkpoint; a request carries one launch input.
const MESSAGE_LIMIT: usize = 32 * 1024 * 1024;
const COMMAND: &str = "internal graph-launch";

/// What the worker cannot observe for itself once its caller has gone.
#[derive(Serialize, Deserialize)]
struct Request {
    input: Value,
    chair: Option<provenant_records::custody::HolderProcess>,
    invoker: Vec<provenant_supervisor::census::ProcessIdentity>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    result: CommandResult<Value>,
    human: String,
}

/// Hand a handle launch to a worker and report its receipt. `None` leaves the
/// launch to this process: it wants an inline result, belongs to another host or
/// a lane's relay, or no worker could be started.
#[allow(
    clippy::disallowed_methods,
    reason = "a lane's launches go through its relay, which the environment marks"
)]
pub(crate) fn run(input: &Value, globals: &Globals) -> Option<u8> {
    if input["launch_mode"] != "handle"
        || input["explain"] == true
        || !input["host"].is_null()
        || std::env::var_os(provenant_core::consumer_env::PARENT_ATTEMPT_ID).is_some()
    {
        return None;
    }
    let mut argv = vec![std::env::current_exe().ok()?.into_os_string()];
    for (flag, path) in [
        ("--state-dir", &globals.state_dir),
        ("--project", &globals.project),
    ] {
        if let Some(path) = path {
            argv.extend([flag.into(), path.into()]);
        }
    }
    for (flag, given) in [("--json", globals.json), ("--full", globals.full)] {
        if given {
            argv.push(flag.into());
        }
    }
    argv.extend(["internal".into(), "graph-launch".into()]);
    let request = serde_json::to_vec(&Request {
        input: input.clone(),
        chair: provenant_cli::fabric::chair_process(),
        invoker: worktrees::invoking_processes(),
    })
    .ok()?;
    let wait = Duration::from_secs(input["timeout_seconds"].as_u64().unwrap_or(0).max(1));
    let receipt = provenant_os::exec::detached_exchange(
        &argv,
        &std::env::current_dir().ok()?,
        Some(&request),
        wait,
        MESSAGE_LIMIT,
    )
    .ok()?;
    let Receipt { mut result, human } = match receipt {
        Some(receipt) => serde_json::from_slice(&receipt).unwrap_or_else(|error| {
            unresolved(
                input,
                Outcome::Error,
                provenant_run::ErrorKind::LaunchUnknown.code(),
                &format!("the launch process ended without a readable receipt: {error}"),
            )
        }),
        None => unresolved(
            input,
            Outcome::Timeout,
            "TIMEOUT",
            "the launch had not reported a saved graph when --timeout ended; check for it before launching again",
        ),
    };
    for warning in std::mem::take(&mut result.warnings) {
        warn(warning);
    }
    Some(crate::emit(&result, globals, &human, false))
}

/// The launch may or may not have saved its graph. Repeating the same named
/// command is safe: the same input replays the graph it already started.
fn unresolved(input: &Value, outcome: Outcome, code: &str, message: &str) -> Receipt {
    let repair = match input["name"].as_str() {
        Some(name) => format!("provenant status {name}"),
        None => "provenant status --mine".to_owned(),
    };
    let mut result = CommandResult::new("run", outcome, Value::Null);
    result.error = Some(CommandError::new(code, message, None, &repair));
    Receipt {
        result,
        human: String::new(),
    }
}

/// The one receipt a worker sends, whichever of its two senders is first.
struct Delivery<W> {
    writer: Mutex<Option<W>>,
}

impl<W: Write> Delivery<W> {
    /// Whether this receipt was the one sent. A caller that has gone cannot read
    /// it; the launch continues and the graph keeps its outcome.
    fn send(&self, (mut result, human): (CommandResult<Value>, String)) -> bool {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut writer) = writer.take() else {
            return false;
        };
        result.warnings = crate::output::take_warnings();
        if let Ok(mut line) = serde_json::to_vec(&Receipt { result, human }) {
            line.push(b'\n');
            let _ = writer.write_all(&line).and_then(|()| writer.flush());
        }
        true
    }
}

/// The worker: run the launch its caller passed on stdin.
#[allow(
    clippy::disallowed_methods,
    reason = "this worker's stdout is the private receipt pipe its caller reads, not command output"
)]
pub(crate) fn work(globals: &Globals, workers: &'static dyn WorkerObserver) -> u8 {
    let mut bytes = Vec::new();
    let request = std::io::stdin()
        .lock()
        .take(MESSAGE_LIMIT as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())
        .and_then(|_| serde_json::from_slice::<Request>(&bytes).map_err(|error| error.to_string()));
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            return crate::fail(
                COMMAND,
                Outcome::Invalid,
                "LAUNCH_REQUEST",
                &error,
                "run `provenant run`; this command serves it",
                globals,
            );
        }
    };
    provenant_cli::fabric::adopt_chair_process(request.chair);
    worktrees::adopt_invoker(request.invoker);
    let input = request.input;
    let clock = provenant_os::clock::SystemClock::new();
    let finished = CancelToken::new();
    let delivery = Delivery {
        writer: Mutex::new(Some(std::io::stdout())),
    };
    let saved = Mutex::new(None);
    let (result, human) = std::thread::scope(|scope| {
        let announce = |_: &GraphDocument, checkpoint: &GraphCheckpoint| {
            *saved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(checkpoint.graph_id.clone());
            let receipt = graph_interface::admitted(checkpoint, &input, globals);
            let (clock, finished, delivery) = (&clock, &finished, &delivery);
            scope.spawn(move || {
                if crate::advisory::elapses_before(clock, SETTLE_MICROS, finished) {
                    delivery.send(receipt);
                }
            });
        };
        let response = graph_interface::respond(
            "run",
            &input,
            globals,
            workers,
            input["timeout_seconds"].as_u64(),
            Some(&announce),
            &|| false,
        );
        finished.cancel();
        response
    });
    let failure = result.error.as_ref().map(|error| error.message.clone());
    let status = result.status;
    if !delivery.send((result, human))
        && status != Outcome::Ok
        && let Some(failure) = failure
        && let Some(graph) = saved
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        // The caller already has its handle, so the graph carries the failure
        // that the command would have reported.
        record_failure(globals, &graph, &failure);
    }
    0
}

fn record_failure(globals: &Globals, graph: &str, failure: &str) {
    let Ok(resolved) = crate::roots::resolve(
        globals,
        crate::roots::Workspace::Project,
        crate::roots::Product::Optional,
    ) else {
        return;
    };
    let Ok(context) =
        provenant_cli::fabric::Context::open(resolved.roots, &resolved.home, &resolved.project)
    else {
        return;
    };
    let _ = FileJournal::set_advance_note(
        &context.roots.state,
        context.identity.project,
        graph,
        Some(failure),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receipt(graph: &str) -> (CommandResult<Value>, String) {
        (
            CommandResult::new("run", Outcome::Ok, json!({"graph": graph})),
            format!("{graph}\n"),
        )
    }

    #[test]
    fn only_the_first_receipt_reaches_the_caller() {
        let mut written = Vec::new();
        {
            let delivery = Delivery {
                writer: Mutex::new(Some(&mut written)),
            };
            assert!(delivery.send(receipt("first")));
            assert!(!delivery.send(receipt("second")));
        }
        let lines: Vec<_> = written.split_inclusive(|byte| *byte == b'\n').collect();
        assert_eq!(lines.len(), 1);
        let read: Receipt = serde_json::from_slice(lines[0]).unwrap();
        assert_eq!(read.result.data["graph"], "first");
        assert_eq!(read.human, "first\n");
    }

    #[test]
    fn inline_remote_and_explained_launches_stay_in_this_process() {
        let globals = Globals::default();
        for input in [
            json!({"launch_mode": "inline"}),
            json!({"launch_mode": "handle", "host": "peer"}),
            json!({"launch_mode": "handle", "explain": true}),
        ] {
            assert_eq!(run(&input, &globals), None, "{input}");
        }
    }

    #[test]
    fn an_unresolved_launch_names_the_graph_to_read() {
        let named = unresolved(
            &json!({"name": "lane"}),
            Outcome::Timeout,
            "TIMEOUT",
            "late",
        );
        let error = serde_json::to_string(&named.result.error).unwrap();
        assert!(
            error.contains("late") && error.contains("\"lane\""),
            "{error}"
        );
    }
}
