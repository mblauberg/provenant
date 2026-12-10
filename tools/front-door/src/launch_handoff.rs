//! A handle launch runs in its own process.
//!
//! Binding a worktree, building a source view and preparing a provider take from
//! seconds to minutes. A caller that asked for a handle should neither wait for
//! that nor, by dying, interrupt it. The command passes its input to a detached
//! worker, which runs the ordinary launch path. The worker reports the graph as
//! soon as it is saved and the launch's own result when that is known; the
//! command returns the last report it had time for.
//! Spec: docs/specs/run-launch.md#handle-launches
use crate::graph_interface;
use provenant_cli::Globals;
use provenant_confinement::worktrees::{self, WorkerObserver};
use provenant_fabric_runtime::graph::{FileJournal, GraphCheckpoint, GraphDocument};
use provenant_records::warning::{Dedup, Warning, warn};
use provenant_records::{CommandError, CommandResult, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Duration;

/// How long the command waits for a saved launch to finish. Most launch refusals
/// arrive within it, so a caller usually still reads them here.
const SETTLE: Duration = Duration::from_secs(5);
/// A report carries one graph's checkpoint; a request carries one launch input.
const MESSAGE_LIMIT: usize = 32 * 1024 * 1024;
const COMMAND: &str = "internal graph-launch";

type Response = (CommandResult<Value>, String);

/// What the worker cannot observe for itself once its caller has gone.
#[derive(Serialize, Deserialize)]
struct Request {
    input: Value,
    /// The caller's output flags: `internal` commands take none of their own.
    json: bool,
    full: bool,
    chair: Option<provenant_records::custody::HolderProcess>,
    invoker: Vec<provenant_supervisor::census::ProcessIdentity>,
}

#[derive(Serialize, Deserialize)]
struct Report {
    result: CommandResult<Value>,
    human: String,
    /// Raised since the previous report, each with whether it is shown once per
    /// change, which a warning's own wire form omits.
    warnings: Vec<(Warning, bool)>,
    /// The launch has finished, so no further report follows.
    finished: bool,
}

/// Hand a handle launch to a worker and report its answer. `None` leaves the
/// launch to this process: it wants an inline result or a queue's receipt,
/// belongs to another host or a lane's relay, or no worker could be started.
#[allow(
    clippy::disallowed_methods,
    reason = "the worker is this executable, started in the caller's directory"
)]
pub(crate) fn run(input: &Value, globals: &Globals) -> Option<u8> {
    if input["launch_mode"] != "handle"
        || input["explain"] == true
        || !input["host"].is_null()
        || crate::fabric::is_queue_submission(input)
        || provenant_cli::fabric::in_lane()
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
    argv.extend(["internal".into(), "graph-launch".into()]);
    let request = serde_json::to_vec(&Request {
        input: input.clone(),
        json: globals.json,
        full: globals.full,
        chair: provenant_cli::fabric::chair_process(),
        invoker: worktrees::invoking_processes(),
    })
    .ok()?;
    let mut reports = Reports::default();
    let expired = provenant_os::exec::detached_exchange(
        &argv,
        &std::env::current_dir().ok()?,
        &request,
        Duration::from_secs(input["timeout_seconds"].as_u64().unwrap_or(0).max(1)),
        MESSAGE_LIMIT,
        |line| reports.receive(line),
    )
    .ok()?;
    for (warning, once) in std::mem::take(&mut reports.warnings) {
        warn(if once {
            warning.once_per_change()
        } else {
            warning
        });
    }
    let (result, human) = reports.conclude(input, expired);
    Some(crate::emit(&result, globals, &human, false))
}

/// What the command has heard from its worker.
#[derive(Default)]
struct Reports {
    latest: Option<Response>,
    warnings: Vec<(Warning, bool)>,
    refusal: Option<String>,
}

impl Reports {
    /// Keep one report and say how much longer another is worth waiting for.
    fn receive(&mut self, line: &[u8]) -> Option<Duration> {
        let Ok(report) = serde_json::from_slice::<Report>(line) else {
            // A worker that refuses its request prints an ordinary envelope.
            self.refusal = Some(String::from_utf8_lossy(line).trim().to_owned());
            return None;
        };
        self.latest = Some((report.result, report.human));
        self.warnings.extend(report.warnings);
        (!report.finished).then_some(SETTLE)
    }

    /// A reported graph is the answer however the wait ended.
    fn conclude(self, input: &Value, expired: bool) -> Response {
        self.latest.unwrap_or_else(|| {
            if expired {
                unresolved(
                    input,
                    Outcome::Timeout,
                    "TIMEOUT",
                    "the launch had not saved its graph when --timeout ended and may still do so; check for it before launching again",
                )
            } else {
                unresolved(
                    input,
                    Outcome::Error,
                    provenant_run::ErrorKind::LaunchUnknown.code(),
                    &match self.refusal {
                        Some(refusal) => format!(
                            "the launch process gave no readable report: {}",
                            provenant_core::bounded_line(&refusal, 512)
                        ),
                        None => "the launch process ended without a report".to_owned(),
                    },
                )
            }
        })
    }
}

/// The launch may or may not have saved its graph. Repeating the same named
/// command is safe: the same input replays the graph it already started.
fn unresolved(input: &Value, outcome: Outcome, code: &str, message: &str) -> Response {
    let repair = match input["name"].as_str() {
        Some(name) => format!("provenant status {name}"),
        None => "provenant status --mine".to_owned(),
    };
    let mut result = CommandResult::new("run", outcome, Value::Null);
    result.error = Some(CommandError::new(code, message, None, &repair));
    (result, String::new())
}

/// Send one report. A caller that has gone cannot read it; the launch continues
/// and the graph keeps its outcome.
fn send(mut writer: impl Write, (result, human): Response, warnings: Vec<Warning>, finished: bool) {
    let report = Report {
        result,
        human,
        warnings: warnings
            .into_iter()
            .map(|warning| {
                let once = warning.dedup == Dedup::PerChange;
                (warning, once)
            })
            .collect(),
        finished,
    };
    if let Ok(mut line) = serde_json::to_vec(&report) {
        line.push(b'\n');
        let _ = writer.write_all(&line).and_then(|()| writer.flush());
    }
}

/// The worker: run the launch its caller passed on stdin.
#[allow(
    clippy::disallowed_methods,
    reason = "this worker's stdout is the private pipe its caller reads, not command output"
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
                // Only a JSON refusal goes to stdout, which the caller reads.
                &Globals {
                    json: true,
                    full: globals.full,
                    state_dir: globals.state_dir.clone(),
                    project: globals.project.clone(),
                },
            );
        }
    };
    provenant_cli::fabric::adopt_chair_process(request.chair);
    worktrees::adopt_invoker(request.invoker);
    let globals = &Globals {
        json: request.json,
        full: request.full,
        state_dir: globals.state_dir.clone(),
        project: globals.project.clone(),
    };
    let input = request.input;
    let saved = Mutex::new(None);
    let (result, human) = std::thread::scope(|scope| {
        let announce = |document: &GraphDocument, checkpoint: &GraphCheckpoint| {
            *saved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(checkpoint.graph_id.clone());
            let admitted = graph_interface::admitted(document, checkpoint, &input, globals);
            let warnings = crate::output::take_warnings();
            // A suspended caller can leave the pipe full. The launch goes on;
            // the scope keeps this report ahead of the final one.
            scope.spawn(move || send(std::io::stdout(), admitted, warnings, false));
        };
        let (result, human) = graph_interface::respond(
            "run",
            &input,
            globals,
            workers,
            input["timeout_seconds"].as_u64(),
            Some(&announce),
            &|| false,
        );
        // The caller may already have returned the saved graph, so the graph
        // carries the failure that the command would have reported. Record it
        // before waiting for a caller that has stopped reading.
        if result.status != Outcome::Ok
            && let Some(error) = &result.error
            && let Some(graph) = saved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        {
            record_failure(globals, &graph, &error.message);
        }
        (result, human)
    });
    send(
        std::io::stdout(),
        (result, human),
        crate::output::take_warnings(),
        true,
    );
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
    use provenant_records::warning::{NAME_ALIAS_USED, detected_source};
    use serde_json::json;

    fn line(graph: &str, warnings: Vec<Warning>, finished: bool) -> Vec<u8> {
        let result = CommandResult::new("run", Outcome::Ok, json!({"graph": graph}));
        let mut line = Vec::new();
        send(
            &mut line,
            (result, format!("{graph}\n")),
            warnings,
            finished,
        );
        line
    }

    // Spec: docs/specs/run-launch.md#handle-launches
    #[test]
    fn a_saved_graph_is_the_answer_however_the_wait_ends() {
        for expired in [true, false] {
            let mut reports = Reports::default();
            assert_eq!(
                reports.receive(&line("saved", Vec::new(), false)),
                Some(SETTLE)
            );
            let (result, human) = reports.conclude(&json!({}), expired);
            assert_eq!(result.status, Outcome::Ok);
            assert_eq!(result.data["graph"], "saved");
            assert_eq!(human, "saved\n");
        }
    }

    #[test]
    fn the_finished_report_replaces_the_saved_one_and_keeps_its_warnings() {
        let warning = || {
            Warning::new(
                NAME_ALIAS_USED,
                "early".to_owned(),
                detected_source(NAME_ALIAS_USED),
            )
        };
        let mut reports = Reports::default();
        reports.receive(&line("saved", vec![warning().once_per_change()], false));
        assert_eq!(
            reports.receive(&line("finished", vec![warning()], true)),
            None
        );
        let once: Vec<_> = reports.warnings.iter().map(|(_, once)| *once).collect();
        assert_eq!(once, [true, false]);
        let (result, _) = reports.conclude(&json!({}), false);
        assert_eq!(result.data["graph"], "finished");
    }

    #[test]
    fn a_launch_without_a_report_names_the_graph_to_read() {
        for (expired, outcome) in [(true, Outcome::Timeout), (false, Outcome::Error)] {
            let (result, _) = Reports::default().conclude(&json!({"name": "lane"}), expired);
            assert_eq!(result.status, outcome);
            let error = serde_json::to_string(&result.error).unwrap();
            assert!(error.contains("\"lane\""), "{error}");
        }
    }

    #[test]
    fn a_worker_that_cannot_start_the_launch_says_why() {
        let mut reports = Reports::default();
        assert_eq!(reports.receive(b"flag refused\n"), None);
        let (result, _) = reports.conclude(&json!({}), false);
        assert!(result.error.unwrap().message.contains("flag refused"));
    }

    #[test]
    fn a_truncated_request_is_refused() {
        let request = serde_json::to_vec(&Request {
            input: json!({"name": "lane"}),
            json: true,
            full: false,
            chair: None,
            invoker: worktrees::invoking_processes(),
        })
        .unwrap();
        assert!(serde_json::from_slice::<Request>(&request).is_ok());
        for end in 0..request.len() {
            assert!(serde_json::from_slice::<Request>(&request[..end]).is_err());
        }
    }

    #[test]
    fn inline_remote_queue_and_explained_launches_stay_in_this_process() {
        let globals = Globals::default();
        for input in [
            json!({"launch_mode": "inline"}),
            json!({"launch_mode": "handle", "host": "peer"}),
            json!({"launch_mode": "handle", "op": "run", "template": "deliver", "over": ["1"]}),
            json!({"launch_mode": "handle", "explain": true}),
        ] {
            assert_eq!(run(&input, &globals), None, "{input}");
        }
    }
}
