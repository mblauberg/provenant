//! Process edge for local catalogue reads.
use provenant_cli::{Globals, RenderError, RenderMode, console::Console};
use provenant_core::CancelToken;
use provenant_records::warning::{self, RESULT_TOO_LARGE, Warning};
use provenant_records::{CommandError, CommandResult, Outcome};
use std::io;

#[allow(clippy::disallowed_methods)] // The process edge establishes the real-time deadline.
pub fn run(command: Console, globals: &Globals) -> u8 {
    if matches!(command, Console::Open) {
        return open(globals);
    }
    let leaf = match &command {
        Console::Changes { .. } => "console changes",
        Console::Board { .. } => "console board",
        Console::Tree { .. } => "console tree",
        Console::Overview => "console overview",
        Console::Open => "console open",
        Console::Projects => "console projects",
        Console::Sessions { .. } => "console sessions",
        Console::Detail { .. } => "console detail",
        Console::Search { .. } => "console search",
    };
    let result = (|| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let resolved = crate::roots::resolve(
            globals,
            crate::roots::Workspace::Project,
            crate::roots::Product::Optional,
        )?;
        let selected = if globals.project.is_some() {
            use provenant_confinement::{UtilityBudget, UtilityRuntime};
            let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
            let runtime = UtilityRuntime::read_only(git, resolved.roots.state.as_path())?;
            let executor = provenant_os::exec::SystemExecutor::new(1)?;
            let budget = UtilityBudget::bounded(std::time::Duration::from_secs(5))?;
            let location = runtime
                .project_location(&executor, &resolved.project, budget, &CancelToken::new())?
                .location;
            match provenant_config::lookup_project(&resolved.roots, &location)? {
                Some(binding) => Some(binding.project_id()),
                None => return Err("selected project is not registered".into()),
            }
        } else {
            None
        };
        let local = provenant_cli::console::read(&resolved.roots, selected, &command)?;
        if matches!(command, Console::Detail { .. })
            && local["reason"] == "remote_detail_requires_host_read"
        {
            let host = local["lane_id"]["host"]
                .as_str()
                .ok_or("invalid remote detail ID")?;
            let attempt = local["lane_id"]["attempt_id"]
                .as_str()
                .ok_or("invalid remote detail ID")?;
            let context = provenant_cli::fabric::Context::open_read_only(
                resolved.roots,
                &resolved.home,
                &resolved.project,
            )?;
            let Some(peer) = context.peer_host(host) else {
                return Ok(
                    serde_json::json!({"lane_id":{"host":host,"attempt_id":attempt},"status":"unavailable","reason":"unknown_peer"}),
                );
            };
            use provenant_core::Clock;
            let clock = provenant_os::clock::SystemClock::new();
            let seconds = context.config.limits.peer_seconds;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
            let budget = provenant_core::WaitBudget::cli(clock.mono_now(), seconds)?;
            let executor = provenant_os::exec::SystemExecutor::new(1)?;
            let action = provenant_fabric_runtime::hosts::PeerAction::ConsoleDetail {
                extra: Default::default(),
                id: attempt.to_owned(),
            };
            let result = read_peers(vec![peer], deadline, move |host| {
                context.peer_with(
                    &executor,
                    &provenant_os::clock::SystemClock::new(),
                    host,
                    action.clone(),
                    budget,
                    &CancelToken::new(),
                )
            });
            return Ok(compose_detail(
                peer,
                attempt,
                result.into_iter().next().and_then(|(_, result)| result),
            ));
        }
        let (hosts, action) = match &command {
            Console::Board {
                hosts: Some(hosts),
                all,
                limit,
                ..
            } => (
                hosts,
                provenant_fabric_runtime::hosts::PeerAction::ConsoleBoard {
                    extra: Default::default(),
                    all: *all,
                    limit: *limit,
                    selected: selected.is_some(),
                },
            ),
            Console::Tree {
                hosts: Some(hosts),
                max_depth,
                max_nodes,
                detail,
                subtree,
                ..
            } => (
                hosts,
                provenant_fabric_runtime::hosts::PeerAction::ConsoleTree {
                    extra: Default::default(),
                    max_depth: *max_depth,
                    max_nodes: *max_nodes,
                    detail: *detail,
                    selected: selected.is_some(),
                    subtree: subtree.clone(),
                },
            ),
            _ => return Ok(local),
        };
        let context = provenant_cli::fabric::Context::open_read_only(
            resolved.roots,
            &resolved.home,
            &resolved.project,
        )?;
        let mut chosen = std::collections::BTreeSet::new();
        if hosts == "all" {
            chosen.extend(context.config.peers.values().map(|peer| peer.host));
        } else {
            for name in hosts.split(',') {
                if name == "local" {
                    continue;
                }
                chosen.insert(context.peer_host(name).ok_or("unknown peer host")?);
            }
        }
        use provenant_core::Clock;
        let clock = provenant_os::clock::SystemClock::new();
        let seconds = context.config.limits.peer_seconds;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        let budget = provenant_core::WaitBudget::cli(clock.mono_now(), seconds)?;
        let executor = provenant_os::exec::SystemExecutor::new(8)?;
        let mut hosts: Vec<_> = chosen.into_iter().collect();
        hosts.sort_by_key(|host| {
            context
                .config
                .peers
                .iter()
                .find_map(|(label, peer)| (peer.host == *host).then_some(label.clone()))
        });
        let results = read_peers(hosts, deadline, move |host| {
            context.peer_with(
                &executor,
                &provenant_os::clock::SystemClock::new(),
                host,
                action.clone(),
                budget,
                &CancelToken::new(),
            )
        });
        let requested_subtree = match &command {
            Console::Tree { subtree, .. } => subtree.as_deref(),
            _ => None,
        };
        compose_peers(
            local,
            matches!(command, Console::Board { .. }),
            requested_subtree,
            results,
        )
        .map_err(Into::into)
    })();
    let result = match result {
        Ok(value) => CommandResult::new(leaf, Outcome::Ok, Some(value)),
        Err(error) => {
            let (status, code) = match error.downcast_ref::<provenant_cli::console::Error>() {
                Some(
                    provenant_cli::console::Error::Cursor
                    | provenant_cli::console::Error::InvalidSession
                    | provenant_cli::console::Error::BoardCursor
                    | provenant_cli::console::Error::SearchCursor
                    | provenant_cli::console::Error::InvalidGenerations,
                ) => (Outcome::Invalid, "CATALOGUE_INPUT"),
                _ => (Outcome::Error, "CATALOGUE"),
            };
            let mut result = CommandResult::new(leaf, status, None);
            result.error = Some(CommandError::new(
                code,
                error.to_string(),
                None,
                vec![provenant_records::command_result::NextStep::condition(
                    if code == "CATALOGUE_INPUT" {
                        "pass a valid cursor or generation, then rerun the console command"
                    } else {
                        "check the reported console catalogue error, then rerun the console command"
                    },
                )],
            ));
            result
        }
    };
    let human = if globals.json {
        String::new()
    } else {
        result
            .data
            .as_ref()
            .map(provenant_cli::terse)
            .unwrap_or_default()
    };
    render(
        &result,
        globals,
        &human,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

/// Name of the bundle `apps/quota-menubar/bundle` assembles, which holds the console and the menu agent.
const APP_NAME: &str = "Provenant Console";
/// Bundle identifier of the console app; LaunchServices resolves it wherever the app is installed.
const BUNDLE_ID: &str = "dev.provenant.console";
const REPAIR: &str = "Run `provenant upgrade` or build the app with apps/quota-menubar/bundle and copy it to ~/Applications, then retry.";

fn run_system(argv: &[&str], seconds: u64) -> Option<provenant_os::exec::ExecOutcome> {
    use provenant_os::exec::Executor;
    let argv: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
    provenant_os::exec::SystemExecutor::new(1)
        .and_then(|executor| {
            executor.execute(provenant_os::exec::ExecOptions::new(
                &argv,
                std::path::Path::new("/"),
                std::time::Duration::from_secs(seconds),
            ))
        })
        .ok()
        .filter(|outcome| {
            matches!(
                outcome.termination,
                provenant_os::exec::Termination::Exit(0)
            )
        })
}

/// The pid in `lsappinfo info -only pid` output (`"pid"=123`); absent while the app is not running.
fn running_pid(lsappinfo: &str) -> Option<u32> {
    let rest = lsappinfo.split("\"pid\"=").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|pid| *pid > 0)
}

/// A fresh console-written acknowledgement must belong to the running process.
/// A PID alone (including an app stalled before creating its window) is insufficient.
fn window_acknowledged(previous: Option<&str>, current: Option<&str>, pid: Option<u32>) -> bool {
    current.is_some_and(|current| {
        Some(current) != previous
            && current.split_once('\n').is_some_and(|(owner, nonce)| {
                !nonce.is_empty()
                    && pid.is_some()
                    && owner.parse::<u32>().ok().filter(|pid| *pid > 0) == pid
            })
    })
}

// Waiting for the console's window acknowledgement is a bounded real-time OS operation.
#[allow(clippy::disallowed_methods)]
fn console_window_ready(marker: &std::path::Path, previous: Option<&str>) -> bool {
    for _ in 0..20 {
        if run_system(
            &[
                "/usr/bin/lsappinfo",
                "info",
                "-only",
                "pid",
                "-app",
                BUNDLE_ID,
            ],
            5,
        )
        .is_some_and(|outcome| {
            window_acknowledged(
                previous,
                std::fs::read_to_string(marker).ok().as_deref(),
                running_pid(&String::from_utf8_lossy(&outcome.stdout.bytes)),
            )
        }) {
            return true;
        }
        std::thread::park_timeout(std::time::Duration::from_millis(250));
    }
    false
}

/// Opens the console by bundle identifier and waits for a newly presented window.
// The console renders its own bounded result at the binary edge; folding it into
// output.rs is a follow-up.
#[allow(clippy::disallowed_methods)]
fn open(globals: &Globals) -> u8 {
    // LaunchServices launches in the login account, independently of a CLI HOME override.
    let marker = provenant_os::sys::account(provenant_os::sys::Account::Current)
        .ok()
        .flatten()
        .map(|account| std::path::PathBuf::from(account.home))
        .map(|home| home.join("Library/Caches/dev.provenant.console/window-ready"));
    let previous = marker
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok());
    let result = if cfg!(target_os = "macos") {
        if run_system(&["/usr/bin/open", "-b", BUNDLE_ID], 10).is_none() {
            unavailable(format!(
                "{APP_NAME} is not installed. Build it with apps/quota-menubar/bundle and copy the app to /Applications or ~/Applications."
            ))
        } else if marker
            .as_ref()
            .is_some_and(|path| console_window_ready(path, previous.as_deref()))
        {
            CommandResult::new(
                "console open",
                Outcome::Ok,
                Some(serde_json::json!({"app": APP_NAME, "bundle_id": BUNDLE_ID})),
            )
        } else {
            let mut result = unavailable(format!(
                "{APP_NAME} was asked to open but did not acknowledge a visible window."
            ));
            if let Some(error) = result.error.as_mut() {
                error.code = "console_window_not_ready".into();
                error.next = vec![provenant_records::command_result::NextStep::condition(
                    REPAIR,
                )];
            }
            result
        }
    } else {
        unavailable("The console app runs on macOS only.".into())
    };
    let human = match (&result.data, &result.error) {
        (Some(_), _) => format!("Opened {APP_NAME}"),
        (_, Some(error)) => match error.next.first() {
            Some(next) => format!("{}\n{}", error.message, next.display_text()),
            None => error.message.clone(),
        },
        _ => String::new(),
    };
    render(
        &result,
        globals,
        &human,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

fn unavailable(message: String) -> CommandResult<Option<serde_json::Value>> {
    let mut result = CommandResult::new("console open", Outcome::Error, None);
    result.error = Some(CommandError::new(
        "CONSOLE_APP_UNAVAILABLE",
        message,
        None,
        vec![provenant_records::command_result::NextStep::condition(
            "run `provenant install` to provide the console app, then rerun `provenant console open`",
        )],
    ));
    result
}

fn compose_detail(
    host: provenant_core::HostId,
    attempt: &str,
    result: Option<
        Result<provenant_fabric_runtime::hosts::PeerResult, provenant_cli::fabric::PeerFailure>,
    >,
) -> serde_json::Value {
    use provenant_fabric_runtime::hosts::PeerResult;
    match result {
        Some(Ok(PeerResult::Console { mut data, .. }))
            if data["schema_version"] == 1
                && matches!(
                    data["status"].as_str(),
                    Some("found" | "missing" | "unavailable")
                )
                && data["lane_id"]["attempt_id"] == attempt =>
        {
            if let Some(lane) = data
                .get_mut("lane_id")
                .and_then(serde_json::Value::as_object_mut)
            {
                lane.insert("host".into(), serde_json::json!(host));
            }
            data
        }
        _ => {
            serde_json::json!({"schema_version":1,"lane_id":{"host":host,"attempt_id":attempt},"status":"unavailable","reason":"peer_unavailable"})
        }
    }
}

fn compose_peers(
    local: serde_json::Value,
    board: bool,
    requested_subtree: Option<&str>,
    results: Vec<(
        provenant_core::HostId,
        Option<
            Result<provenant_fabric_runtime::hosts::PeerResult, provenant_cli::fabric::PeerFailure>,
        >,
    )>,
) -> Result<serde_json::Value, &'static str> {
    use provenant_fabric_runtime::{coordination::facade::FacadeError, hosts::PeerResult};
    let mut boards = Vec::new();
    let mut trees = Vec::new();
    for (host, result) in results {
        let Some(result) = result else {
            if board {
                boards.push(provenant_cli::console::peer::PeerBoard {
                    host,
                    observation: provenant_cli::console::peer::BoardObservation::Unreachable,
                });
            } else {
                trees.push(provenant_cli::console::tree_peer::PeerTree {
                    host,
                    observation: provenant_cli::console::tree_peer::TreeObservation::Unreachable,
                });
            }
            continue;
        };
        let unsupported = matches!(&result, Err(failure) if matches!(*failure.error, FacadeError::PeerVersion | FacadeError::PeerProtocolMismatch { .. } | FacadeError::ContinuationUnsupported));
        let unavailable = matches!(&result, Err(failure) if matches!(*failure.error, FacadeError::HomeUnavailable | FacadeError::Timeout));
        if board {
            use provenant_cli::console::peer::{BoardObservation as O, PeerBoard};
            let observation = match result {
                Ok(PeerResult::Console { data: page, .. }) => O::Page(page),
                _ if unsupported => O::Unsupported,
                _ if unavailable => O::Unreachable,
                _ => O::Page(serde_json::Value::Null),
            };
            boards.push(PeerBoard { host, observation });
        } else {
            use provenant_cli::console::tree_peer::{PeerTree, TreeObservation as O};
            let observation = match result {
                Ok(PeerResult::Console { data: mut tree, .. }) => {
                    if let Some(root) = requested_subtree
                        && tree["subtree"]["root"] != serde_json::json!(root)
                    {
                        tree["coverage"]["nested_runs"] = serde_json::json!("partial");
                        tree["peer_warning"] = serde_json::json!(
                            "peer does not support subtree selection; returned whole tree"
                        );
                    }
                    O::Tree(tree)
                }
                _ if unsupported => O::Unsupported,
                _ if unavailable => O::Unreachable,
                _ => O::Tree(serde_json::Value::Null),
            };
            trees.push(PeerTree { host, observation });
        }
    }
    if board {
        provenant_cli::console::peer::compose_board(local, boards)
    } else {
        provenant_cli::console::tree_peer::compose_tree(local, trees)
    }
}

// Detached workers prevent transport cleanup or a late reply from extending the deadline.
#[allow(clippy::disallowed_methods)] // This is the real-time wait boundary for peer reads.
fn read_peers<K, V, F>(hosts: Vec<K>, deadline: std::time::Instant, read: F) -> Vec<(K, Option<V>)>
where
    K: Clone + Send + Sync + 'static,
    V: Send + 'static,
    F: Fn(K) -> V + Send + Sync + 'static,
{
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::Instant;

    let hosts = Arc::new(hosts);
    let next = Arc::new(AtomicUsize::new(0));
    let read = Arc::new(read);
    let (sender, receiver) = mpsc::channel();
    for _ in 0..hosts.len().min(8) {
        let (hosts, next, read, sender) =
            (hosts.clone(), next.clone(), read.clone(), sender.clone());
        std::thread::spawn(move || {
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(host) = hosts.get(index) else { break };
                if Instant::now() >= deadline {
                    break;
                }
                let value = read(host.clone());
                let finished = Instant::now();
                if sender.send((index, value, finished)).is_err() {
                    break;
                }
            }
        });
    }
    drop(sender);
    let mut results: Vec<Option<V>> = (0..hosts.len()).map(|_| None).collect();
    while let Ok((index, value, finished)) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if finished <= deadline {
            results[index] = Some(value);
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    hosts.iter().cloned().zip(results).collect()
}

// Never publish an overflow artefact, including when rendering errors. An
// oversized view is bounded and warned about, never refused: the result still
// arrives, with an explicit marker for the bytes that could not be shown.
fn render(
    result: &CommandResult<Option<serde_json::Value>>,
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
    let board = result.command == "console board";
    let source = if board {
        "--limit"
    } else {
        "COMMAND_RESULT_MAX_BYTES"
    };
    let repair = if board {
        "reduce --limit; if --limit 1 still fails, inspect bounded artefacts with `provenant output ATTEMPT`"
    } else {
        "narrow the selection"
    };
    let clipped;
    let mode = if oversized {
        let (text, omitted) =
            provenant_cli::clip_for_output(human, provenant_cli::MAX_RESULT_BYTES);
        clipped = text;
        warning::warn(capped_warning(&result.command, source, repair, omitted));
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
            // JSON cannot be clipped mid-object: page a bounded marker that
            // names the cap and the omitted size instead of the refusal. The
            // cap notice is a typed warning carried on the bounded envelope,
            // never a bare line on stderr under `--json`.
            // Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
            let omitted = full_bytes.saturating_sub(provenant_cli::MAX_RESULT_BYTES);
            let marker = serde_json::json!({
                "truncated": true,
                "omitted_bytes": omitted,
                "source": source,
                "repair": repair,
            });
            let mut bounded = CommandResult::new(&result.command, result.status, Some(marker));
            bounded.error = result
                .error
                .as_ref()
                .map(|error| provenant_cli::bounded_error(error, 512));
            bounded.warnings =
                take_cap_warning(capped_warning(&result.command, source, repair, omitted));
            let _ = provenant_cli::render(&bounded, RenderMode::Json, stdout);
            provenant_cli::exit_status(&result.status)
        }
        Err(error) => {
            let mut failure = CommandResult::new(&result.command, Outcome::Error, ());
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

/// The one warning for a capped console view: names the rule, the source that
/// set the cap, the omitted size and the way to see more.
/// Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
fn capped_warning(command: &str, source: &str, repair: &str, omitted: usize) -> Warning {
    Warning::new(
        RESULT_TOO_LARGE,
        format!("[RESULT_TOO_LARGE] {command} exceeds 1 MiB (source: {source}); showing a bounded view with {omitted} bytes omitted"),
     provenant_records::warning::detected_source(RESULT_TOO_LARGE))
    .next_step(provenant_records::command_result::NextStep::condition(repair))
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

#[cfg(test)]
mod tests {
    #[test]
    fn console_window_requires_fresh_ack_even_when_process_runs_without_window() {
        use super::window_acknowledged;
        assert!(!window_acknowledged(None, None, Some(4242)));
        assert!(!window_acknowledged(
            Some("4242\nold"),
            Some("4242\nold"),
            Some(4242)
        ));
        assert!(!window_acknowledged(None, Some("4241\nnew"), Some(4242)));
        assert!(!window_acknowledged(None, Some("bad\nnew"), None));
        assert!(window_acknowledged(
            Some("4242\nold"),
            Some("4242\nnew"),
            Some(4242)
        ));
    }
    #[test]
    fn lsappinfo_pid_output_means_running_only_with_a_pid() {
        assert_eq!(super::running_pid("\"pid\"=4242 \n"), Some(4242));
        assert_eq!(super::running_pid(""), None);
        assert_eq!(super::running_pid("\"pid\"=[ NULL ]\n"), None);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Exercise real elapsed time and late replies.
    fn slow_peers_share_deadline_and_preserve_local_board() {
        use provenant_core::{AttemptId, HostId, ProjectId};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::{Duration, Instant};

        let hosts = vec![HostId::from_bytes([2; 16]), HostId::from_bytes([3; 16])];
        let project = ProjectId::from_bytes([5; 16]);
        let key = provenant_records::WorkKey::new(project, "graph", "node", 1).unwrap();
        let local = serde_json::json!({"lanes":[{
            "lane_id":{"host":HostId::from_bytes([1; 16]),"key":key,"attempt_id":AttemptId::from_bytes([4; 16])},
            "metadata":{"attempt":{"project_id":project}}
        }],"next_cursor":"local-cursor","coverage":{"scope":"local"}});
        let start = Instant::now();
        let budget = Duration::from_millis(300);
        let released = Arc::new(AtomicBool::new(false));
        let gate = released.clone();
        let results = super::read_peers(hosts.clone(), start + budget, move |_| {
            let _ = provenant_test_support::wait_for(
                "peer release",
                Duration::from_secs(5),
                || gate.load(Ordering::Acquire),
                |released| *released,
            );
            Ok(provenant_fabric_runtime::hosts::PeerResult::Console {
                data: serde_json::Value::Null,
                extra: Default::default(),
            })
        });
        released.store(true, Ordering::Release);
        assert!(results.iter().all(|(_, result)| result.is_none()));
        let composed = super::compose_peers(local.clone(), true, None, results).unwrap();
        assert_eq!(composed["lanes"], local["lanes"]);
        assert_eq!(composed["next_cursor"], local["next_cursor"]);
        for (index, host) in hosts.iter().enumerate() {
            assert_eq!(
                composed["coverage"]["peers"][index]["host"],
                serde_json::json!(host)
            );
            assert_eq!(composed["coverage"]["peers"][index]["state"], "unreachable");
        }
    }

    // Spec: docs/specs/lane-contracts.md#shared-notes
    #[test]
    fn older_console_tree_peer_keeps_whole_result_with_partial_warning() {
        use provenant_core::{AttemptId, HostId, ProjectId};

        let remote = HostId::from_bytes([22; 16]);
        let project = ProjectId::from_bytes([23; 16]);
        let attempt = AttemptId::from_bytes([24; 16]);
        let key = provenant_records::WorkKey::new(project, "graph", "node", 1).unwrap();
        let tree = serde_json::json!({
            "nodes":[{"lane_id":{"host":remote,"project_id":project,"key":key,"attempt_id":attempt}}],
            "edges":[],"coverage":{"host":remote,"runs":"complete","nested_runs":"complete"},
            "truncated":false
        });
        let result = super::compose_peers(
            serde_json::json!({"nodes":[],"edges":[],"coverage":{"nested_runs":"complete"}}),
            false,
            Some("requested-root"),
            vec![(
                remote,
                Some(Ok(provenant_fabric_runtime::hosts::PeerResult::Console {
                    data: tree,
                    extra: Default::default(),
                })),
            )],
        )
        .unwrap();
        assert_eq!(result["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(result["coverage"]["peers"][0]["state"], "partial");
        assert_eq!(
            result["coverage"]["peers"][0]["warning"],
            "peer does not support subtree selection; returned whole tree"
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // The reader receives its real deadline at the edge.
    fn peer_reads_start_concurrently() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};
        let (started, observed) = mpsc::channel();
        let released = Arc::new(AtomicBool::new(false));
        let gate = released.clone();
        let reader = std::thread::spawn(move || {
            super::read_peers(
                vec![1, 2],
                Instant::now() + Duration::from_secs(5),
                move |host| {
                    started.send(host).unwrap();
                    provenant_test_support::wait_for(
                        "peer release",
                        Duration::from_secs(5),
                        || gate.load(Ordering::Acquire),
                        |released| *released,
                    )
                    .unwrap();
                    host
                },
            )
        });
        let first = observed.recv_timeout(Duration::from_secs(5));
        let second = observed.recv_timeout(Duration::from_secs(5));
        released.store(true, Ordering::Release);
        let results = reader.join().unwrap();
        assert_ne!(first.unwrap(), second.unwrap());
        assert!(results.iter().all(|(_, value)| value.is_some()));
    }

    #[test]
    fn peer_detail_preserves_data_and_reports_unavailable() {
        use provenant_fabric_runtime::hosts::PeerResult;
        let host = provenant_core::HostId::from_bytes([2; 16]);
        let response = PeerResult::Console {
            data: serde_json::json!({"schema_version":1,"lane_id":{"host":null,"attempt_id":"a"},"status":"found","trace":[1]}),
            extra: Default::default(),
        };
        let detail = super::compose_detail(host, "a", Some(Ok(response)));
        assert_eq!(detail["status"], "found");
        assert_eq!(detail["lane_id"]["host"], serde_json::json!(host));
        assert_eq!(detail["trace"], serde_json::json!([1]));
        let missing = super::compose_detail(host, "a", None);
        assert_eq!(missing["status"], "unavailable");
        assert_eq!(missing["lane_id"]["host"], serde_json::json!(host));
        for data in [
            serde_json::json!({"lane_id":{"attempt_id":"a"},"status":"found"}),
            serde_json::json!({"schema_version":2,"lane_id":{"attempt_id":"a"},"status":"found"}),
            serde_json::json!({"schema_version":1,"lane_id":{"attempt_id":"a"},"status":"invalid"}),
        ] {
            let response = PeerResult::Console {
                data,
                extra: Default::default(),
            };
            assert_eq!(
                super::compose_detail(host, "a", Some(Ok(response)))["reason"],
                "peer_unavailable"
            );
        }
    }

    #[test]
    // Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
    fn oversized_single_board_row_warns_and_pages_a_bounded_marker() {
        let value =
            serde_json::json!({"lanes":[{"metadata":"x".repeat(provenant_cli::MAX_RESULT_BYTES)}]});
        let result = provenant_records::CommandResult::new(
            "console board",
            provenant_records::Outcome::Ok,
            Some(value),
        );
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        assert_eq!(
            super::render(
                &result,
                &provenant_cli::Globals {
                    json: true,
                    full: true,
                    ..Default::default()
                },
                "",
                &mut stdout,
                &mut stderr
            ),
            0
        );
        let paged: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(paged["data"]["truncated"], true);
        assert!(paged["data"]["omitted_bytes"].as_u64().unwrap() > 0);
        assert_eq!(paged["data"]["source"], "--limit");
        let repair = paged["data"]["repair"].as_str().unwrap();
        assert!(repair.contains("reduce --limit"));
        assert!(repair.contains("--limit 1 still fails"));
        assert!(repair.contains("provenant output ATTEMPT"));
        assert!(paged["error"].is_null());
        // Spec: docs/specs/cli.md#warnings-are-typed-values
        assert!(
            paged["warnings"]
                .as_array()
                .expect("warnings")
                .iter()
                .any(|warning| warning["code"] == "RESULT_TOO_LARGE"),
            "{paged}"
        );
        assert!(stderr.is_empty(), "{}", String::from_utf8_lossy(&stderr));
    }

    #[test]
    // Spec: docs/specs/cli.md#one-bounded-envelope-clipped-with-a-warning
    fn oversized_human_catalogue_warns_and_bounds_without_publishing() {
        let row = serde_json::json!({"project_id":"x".repeat(32), "common_dir":{"encoding":"utf8","path":"a".repeat(180)}});
        let value = serde_json::json!({"projects":vec![row; 6500], "coverage":{"scope":"local"}});
        let human = provenant_cli::terse(&value);
        assert!(human.len() > provenant_cli::MAX_RESULT_BYTES);
        let result = provenant_records::CommandResult::new(
            "console projects",
            provenant_records::Outcome::Ok,
            Some(value),
        );
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (status, warnings) = provenant_records::warning::capture(|| {
            super::render(
                &result,
                &provenant_cli::Globals {
                    json: false,
                    full: true,
                    ..Default::default()
                },
                &human,
                &mut stdout,
                &mut stderr,
            )
        });
        assert_eq!(status, 0);
        assert!(!stdout.is_empty());
        assert!(stdout.len() <= provenant_cli::MAX_RESULT_BYTES);
        let text = String::from_utf8(stdout).unwrap();
        assert!(text.contains("bytes omitted"), "{text}");
        // Spec: docs/specs/cli.md#warnings-are-typed-values
        assert!(
            warnings
                .iter()
                .any(|warning| warning.code.as_ref() == "RESULT_TOO_LARGE"),
            "{warnings:?}"
        );
    }
}
