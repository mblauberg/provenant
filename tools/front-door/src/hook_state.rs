//! Lane, pull request and worktree facts for Claude hooks. Each fact comes
//! from this binary's own read commands (`status`, `worktree list`, `pr status`)
//! so the hooks never read another command's store directly. A command that
//! is missing, slow or failing leaves its section marked unavailable. The
//! calls run in parallel under one deadline.
use provenant_cli::Globals;
use provenant_core::{Clock, MonoTime};
use provenant_os::clock::SystemClock;
use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination};
use provenant_workflow::session::{
    CommandPrefix, CustodyLine, DigestScope, LaneLine, SessionState, Unavailable, WorktreeLine,
};
use serde_json::Value;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const OUTPUT_CAP: usize = 512 * 1024;
const LANE_PAGE: &str = "100";
const LISTING_TIME: Duration = Duration::from_secs(3);
const COLLECTION_EXECUTOR_CONCURRENCY: usize = 4;
static SYSTEM_CLOCK: SystemClock = SystemClock;

pub struct Want {
    pub worktrees: bool,
    /// Unix seconds; lanes settled after this count as new.
    pub settled_after_unix: i64,
    pub session: Option<String>,
    /// Project the hook ran in, used to scope custody rows in the digest.
    pub project: Option<String>,
    /// Where the digest looks for custody; from `session.digest.scope`.
    pub scope: DigestScope,
    /// Config layer that set `scope`, shown in the unattended line.
    pub scope_source: Option<String>,
}

/// This binary's own read commands, run in `cwd` with the hook's state root.
/// Deadlines are read from `clock`, so a test drives them without wall time.
pub struct Cli<'a> {
    exe: PathBuf,
    state_dir: Option<&'a Path>,
    cwd: &'a Path,
    executor: &'a dyn Executor,
    clock: &'a dyn Clock,
}
impl<'a> Cli<'a> {
    pub fn new(
        globals: &'a Globals,
        cwd: &'a Path,
        executor: &'a dyn Executor,
    ) -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        Ok(Self {
            exe,
            state_dir: globals.state_dir.as_deref(),
            cwd,
            executor,
            clock: &SYSTEM_CLOCK,
        })
    }

    /// A monotonic deadline `budget` from now on this clock.
    pub fn deadline_after(&self, budget: Duration) -> MonoTime {
        let micros = u64::try_from(budget.as_micros()).unwrap_or(u64::MAX);
        MonoTime::from_micros(self.clock.mono_now().as_micros().saturating_add(micros))
    }

    /// The real-time budget a child may use before `deadline`.
    fn remaining(&self, deadline: MonoTime) -> Duration {
        let micros = deadline
            .as_micros()
            .saturating_sub(self.clock.mono_now().as_micros());
        Duration::from_micros(micros)
    }

    fn argv(&self, args: &[&str]) -> Vec<OsString> {
        let mut argv = vec![self.exe.clone().into_os_string(), "--json".into()];
        if let Some(state) = self.state_dir {
            argv.push("--state-dir".into());
            argv.push(state.as_os_str().to_owned());
        }
        argv.extend(args.iter().map(OsString::from));
        argv
    }

    /// The `data` of a successful command envelope, or a short cause.
    /// The child's budget is the hook's deadline, so it never outlives the hook.
    pub fn data(
        &self,
        args: &[&str],
        limit: Duration,
        deadline: MonoTime,
    ) -> Result<Value, String> {
        let time = limit.min(self.remaining(deadline));
        if time < Duration::from_millis(50) {
            return Err("hook deadline reached".into());
        }
        let argv = self.argv(args);
        let mut options = ExecOptions::new(&argv, self.cwd, time);
        options.stdout = StreamPolicy::Capture { limit: OUTPUT_CAP };
        options.stderr = StreamPolicy::Capture { limit: 2048 };
        let out = self
            .executor
            .execute(options)
            .map_err(|error| format!("could not start: {error}"))?;
        // Read the answer before the timeout flag. A child that wrote its
        // complete envelope and was killed before it could exit still leaves
        // a usable section; dropping that output turns a bounded partial
        // summary into an `unavailable` section the agent cannot act on.
        let envelope: Option<Value> = if out.stdout.truncated {
            None
        } else {
            serde_json::from_slice(&out.stdout.bytes).ok()
        };
        let Some(envelope) = envelope else {
            return Err(if out.timed_out {
                "timed out".into()
            } else {
                match out.termination {
                    Termination::Exit(0) => "unreadable output".into(),
                    Termination::Exit(code) => format!("exit {code}"),
                    _ => "terminated".into(),
                }
            });
        };
        // A complete success envelope is authoritative. A child killed at its
        // deadline ends on a signal, not `Exit(0)`, but its answer is still
        // complete; only an unreadable or refused envelope is a failure.
        if envelope["status"] == "ok" && (out.termination == Termination::Exit(0) || out.timed_out)
        {
            return Ok(envelope["data"].clone());
        }
        let message = envelope["error"]["message"].as_str().unwrap_or("refused");
        Err(provenant_workflow::session::clean(message, 120))
    }

    fn custody_listing(
        &self,
        deadline: MonoTime,
        session: Option<&str>,
    ) -> Result<(Vec<CustodyLine>, Option<String>), String> {
        let time = LISTING_TIME.min(self.remaining(deadline));
        if time < Duration::from_millis(50) {
            return Err("hook deadline reached".into());
        }
        let mut args = vec!["status", "--mine", "--custody-stream", "--limit", LANE_PAGE];
        if let Some(session) = session {
            args.extend(["--session", session]);
        }
        let argv = self.argv(&args);
        let mut options = ExecOptions::new(&argv, self.cwd, time);
        options.stdout = StreamPolicy::Capture { limit: OUTPUT_CAP };
        options.stderr = StreamPolicy::Capture { limit: 2048 };
        let out = self
            .executor
            .execute(options)
            .map_err(|error| format!("could not start: {error}"))?;
        parse_custody_stream(&out.stdout.bytes).ok_or_else(|| {
            if out.timed_out {
                "timed out".into()
            } else {
                "inventory unavailable".into()
            }
        })
    }

    /// Preserve complete inventory records even when the child hits its budget.
    fn worktree_listing(&self, deadline: MonoTime) -> Result<(Vec<WorktreeLine>, usize), String> {
        let time = LISTING_TIME.min(self.remaining(deadline));
        if time < Duration::from_millis(50) {
            return Err("hook deadline reached".into());
        }
        let argv = self.argv(&["worktree", "session-list"]);
        let mut options = ExecOptions::new(&argv, self.cwd, time);
        options.stdout = StreamPolicy::Capture { limit: OUTPUT_CAP };
        options.stderr = StreamPolicy::Capture { limit: 2048 };
        let out = self
            .executor
            .execute(options)
            .map_err(|error| format!("could not start: {error}"))?;
        parse_worktree_stream(&out.stdout.bytes).ok_or_else(|| {
            if out.timed_out {
                "timed out".into()
            } else {
                "inventory unavailable".into()
            }
        })
    }

    fn lane_listing(
        &self,
        deadline: MonoTime,
        settled_after: Option<i64>,
    ) -> Result<(Vec<LaneLine>, Option<String>, usize), String> {
        let time = LISTING_TIME.min(self.remaining(deadline));
        if time < Duration::from_millis(50) {
            return Err("hook deadline reached".into());
        }
        let mut args = vec!["status", "--session-stream", "--limit", LANE_PAGE];
        if settled_after.is_some() {
            args.push("--all");
        }
        let argv = self.argv(&args);
        let mut options = ExecOptions::new(&argv, self.cwd, time);
        options.stdout = StreamPolicy::Capture { limit: OUTPUT_CAP };
        options.stderr = StreamPolicy::Capture { limit: 2048 };
        let out = self
            .executor
            .execute(options)
            .map_err(|error| format!("could not start: {error}"))?;
        parse_lane_stream(&out.stdout.bytes, settled_after).ok_or_else(|| {
            if out.timed_out {
                "timed out".into()
            } else {
                "inventory unavailable".into()
            }
        })
    }
}

fn unavailable_sources(state: &mut SessionState, want: &Want, reason: String) {
    state.unavailable.push(Unavailable {
        source: "lanes".into(),
        reason: reason.clone(),
    });
    if want.worktrees {
        state.unavailable.push(Unavailable {
            source: "worktrees".into(),
            reason,
        });
    }
}

// The hook's real-time deadline is read once here, at the process edge.
#[allow(clippy::disallowed_methods)]
pub fn collect(globals: &Globals, cwd: &Path, want: &Want, deadline: Instant) -> SessionState {
    let mut state = SessionState {
        commands: crate::output::command_prefix(globals, cwd),
        ..Default::default()
    };
    let executor = match SystemExecutor::new(COLLECTION_EXECUTOR_CONCURRENCY) {
        Ok(executor) => executor,
        Err(error) => {
            unavailable_sources(
                &mut state,
                want,
                format!("command executor unavailable: {error}"),
            );
            return state;
        }
    };
    let cli = match Cli::new(globals, cwd, &executor) {
        Ok(cli) => cli,
        Err(error) => {
            unavailable_sources(
                &mut state,
                want,
                format!("current executable unavailable: {error}"),
            );
            return state;
        }
    };
    let deadline = cli.deadline_after(deadline.saturating_duration_since(Instant::now()));
    collect_with_cli(state, &cli, want, deadline)
}

fn collect_with_cli(
    mut state: SessionState,
    cli: &Cli<'_>,
    want: &Want,
    deadline: MonoTime,
) -> SessionState {
    state.current_project = want.project.clone();
    state.scope = want.scope;
    state.scope_source = want.scope_source.clone();
    std::thread::scope(|scope| {
        let active = scope.spawn(move || cli.lane_listing(deadline, None));
        let settled =
            scope.spawn(move || cli.lane_listing(deadline, Some(want.settled_after_unix)));
        let worktrees = want
            .worktrees
            .then(|| scope.spawn(move || cli.worktree_listing(deadline)));
        let custody = scope.spawn(move || cli.custody_listing(deadline, want.session.as_deref()));
        match active.join() {
            Ok(Ok((lanes, next, skipped))) => {
                state.active = lanes;
                state.active_more = next.map(|cursor| next_page(&cursor, false, &state.commands));
                state.active_skipped = skipped;
            }
            Ok(Err(reason)) => state.unavailable.push(Unavailable {
                source: "active lanes".into(),
                reason,
            }),
            Err(_) => state.unavailable.push(Unavailable {
                source: "active lanes".into(),
                reason: "listing worker panicked".into(),
            }),
        }
        match settled.join() {
            Ok(Ok((lanes, next, skipped))) => {
                state.settled = lanes;
                state.settled_more = next.map(|cursor| next_page(&cursor, true, &state.commands));
                state.settled_skipped = skipped;
            }
            Ok(Err(reason)) => state.unavailable.push(Unavailable {
                source: "settled lanes".into(),
                reason,
            }),
            Err(_) => state.unavailable.push(Unavailable {
                source: "settled lanes".into(),
                reason: "listing worker panicked".into(),
            }),
        }
        if let Some(handle) = worktrees {
            match handle.join() {
                Ok(Ok((list, skipped))) => {
                    state.worktrees = list;
                    state.worktrees_skipped = skipped;
                }
                Ok(Err(reason)) => state.unavailable.push(Unavailable {
                    source: "worktrees".into(),
                    reason,
                }),
                Err(_) => state.unavailable.push(Unavailable {
                    source: "worktrees".into(),
                    reason: "listing worker panicked".into(),
                }),
            }
        }
        match custody.join() {
            Ok(Ok((items, next))) => {
                state.custody = items;
                state.custody_more = next.map(|cursor| {
                    state
                        .commands
                        .command(&crate::custody::custody_page_command(
                            want.session.as_deref(),
                            cursor.parse().ok(),
                        ))
                });
            }
            Ok(Err(reason)) => state.unavailable.push(Unavailable {
                source: "custody".into(),
                reason,
            }),
            Err(_) => state.unavailable.push(Unavailable {
                source: "custody".into(),
                reason: "listing worker panicked".into(),
            }),
        }
    });
    state
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}
/// A path as the commands print it: a string, or `{root, relative: {path}}`.
fn wire_path(value: &Value) -> Option<String> {
    if let Some(path) = value.as_str() {
        return Some(path.to_owned());
    }
    let relative = value
        .pointer("/relative/path")
        .or_else(|| value.get("path"))
        .and_then(Value::as_str)?;
    let root = value.get("root").and_then(Value::as_str).unwrap_or("");
    Some(format!(
        "{}/{}",
        root.trim_end_matches('/'),
        relative.trim_start_matches('/')
    ))
}
fn route(lane: &Value) -> String {
    let applied = lane.pointer("/applied_route/model").and_then(text);
    let requested = |key: &str| {
        lane.pointer(&format!("/requested_route/{key}"))
            .and_then(text)
    };
    applied
        .or_else(|| requested("model"))
        .or_else(|| requested("name"))
        .unwrap_or_else(|| "unresolved".into())
}
/// How to list the page after `cursor`, for the same listing the hook read.
/// Only the digits of a cursor are kept, since it reaches a command. A
/// non-default state directory the collector used is made absolute (against
/// the directory the collector ran in) and repeated, quoted for a POSIX shell.
/// A state directory that is not valid UTF-8 or holds control characters
/// cannot be quoted faithfully, so no runnable command is given, only a note.
fn next_page(cursor: &str, settled: bool, commands: &CommandPrefix) -> String {
    let cursor: String = cursor.chars().filter(char::is_ascii_digit).collect();
    let mut command = if settled {
        format!("status --session-stream --all --limit {LANE_PAGE}")
    } else {
        format!("status --session-stream --limit {LANE_PAGE}")
    };
    if !cursor.is_empty() {
        command.push_str(" --cursor ");
        command.push_str(&cursor);
    }
    commands.command(&command)
}
/// Lanes from a `status` listing. With `settled_after_unix`, only lanes that
/// finished later count. The cursor, when present, names a further page the
/// read did not take; settled lanes can finish out of queue order, so a later
/// page may still hold some, and the cursor is reported for both listings.
fn parse_lanes(data: &Value, settled_after_unix: Option<i64>) -> (Vec<LaneLine>, Option<String>) {
    let mut lanes = Vec::new();
    let rows = data["lanes"].as_array().map_or(&[][..], Vec::as_slice);
    for lane in rows {
        // An unreadable terminal attempt has no trustworthy finish time, so
        // keep its diagnostic visible in settled history.
        if let Some(after) = settled_after_unix
            && !(lane["state"] == "unreadable" && lane["terminal"] == true)
        {
            if !lane["state"].as_str().is_some_and(|state| {
                serde_json::from_value::<provenant_records::run::Outcome>(Value::String(
                    state.to_owned(),
                ))
                .is_ok()
            }) {
                continue;
            }
            let finished = lane["finished_at"]
                .as_str()
                .and_then(|at| at.parse::<jiff::Timestamp>().ok())
                .map(|at| at.as_second());
            if finished.is_none_or(|at| at <= after) {
                continue;
            }
        }
        // The lane's target: its work key as `NAME/NODE#N`.
        let key = &lane["key"];
        let id = format!(
            "{}/{}#{}",
            key["graph"].as_str().unwrap_or("?"),
            key["node"].as_str().unwrap_or("?"),
            key["attempt"]
                .as_u64()
                .map_or_else(|| "?".to_owned(), |n| n.to_string())
        );
        lanes.push(LaneLine {
            id,
            state: lane["state"].as_str().unwrap_or("unknown").to_owned(),
            route: route(lane),
            worktree: wire_path(&lane["worktree"]),
            branch: lane.pointer("/delivery/branch").and_then(text),
            reason: lane["reason"].as_str().map(str::to_owned),
        });
    }
    (lanes, data["next_cursor"].as_str().map(str::to_owned))
}

/// Keep complete inspected custody rows and resume before an interrupted row.
fn parse_custody_stream(bytes: &[u8]) -> Option<(Vec<CustodyLine>, Option<String>)> {
    let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
    let header = lines.next()?;
    if !header.ends_with(b"\n") {
        return None;
    }
    let header: Value = serde_json::from_slice(header).ok()?;
    let total = usize::try_from(header.get("total")?.as_u64()?).ok()?;
    if total > 100 {
        return None;
    }
    let mut items = Vec::new();
    let mut inspected = 0;
    let mut last = None;
    for line in lines {
        if !line.ends_with(b"\n") || inspected >= total {
            break;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            break;
        };
        let Some(cursor) = event.get("cursor").and_then(Value::as_u64) else {
            break;
        };
        let Some(item) = event.get("item") else {
            break;
        };
        if !item.is_null() {
            let (Some(subject), Some(project), Some(presence), Some(mine)) = (
                item.get("subject").and_then(Value::as_str),
                item.get("project").and_then(Value::as_str),
                item.get("presence").and_then(Value::as_str),
                item.get("mine").and_then(Value::as_bool),
            ) else {
                break;
            };
            if !matches!(presence, "live" | "unattended" | "unknown") {
                break;
            }
            items.push(CustodyLine {
                subject: subject.into(),
                presence: presence.into(),
                project: project.into(),
                mine,
            });
        }
        inspected += 1;
        last = Some(cursor);
    }
    let next = if inspected < total {
        Some(last.map_or_else(String::new, |cursor| cursor.to_string()))
    } else {
        header
            .get("next")
            .and_then(Value::as_u64)
            .map(|cursor| cursor.to_string())
    };
    Some((items, next))
}

/// The header describes one page; a timed-out partial page resumes after its
/// last complete record rather than skipping the unread tail of that page.
fn parse_lane_stream(
    bytes: &[u8],
    settled_after: Option<i64>,
) -> Option<(Vec<LaneLine>, Option<String>, usize)> {
    let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
    let header = lines.next()?;
    if !header.ends_with(b"\n") {
        return None;
    }
    let header: Value = serde_json::from_slice(header).ok()?;
    let total = usize::try_from(header.get("total")?.as_u64()?).ok()?;
    if total > 100 {
        return None;
    }
    let next = header.get("next").and_then(Value::as_u64);
    let mut rows = Vec::new();
    let mut last = None;
    for line in lines {
        if !line.ends_with(b"\n") || rows.len() >= total {
            break;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            break;
        };
        let Some(cursor) = event.get("cursor").and_then(Value::as_u64) else {
            break;
        };
        let Some(lane) = event.get("lane") else {
            break;
        };
        rows.push(lane.clone());
        last = Some(cursor);
    }
    let skipped = total.saturating_sub(rows.len());
    let continuation = if skipped > 0 {
        Some(last.map_or_else(String::new, |n| n.to_string()))
    } else {
        next.map(|n| n.to_string())
    };
    let (lanes, _) = parse_lanes(&serde_json::json!({"lanes": rows}), settled_after);
    Some((lanes, continuation, skipped))
}
/// Registered worktrees other than the primary checkout, which `git` lists first.
fn parse_worktrees(data: &Value) -> Vec<WorktreeLine> {
    data.as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .skip(1)
        .map(|entry| WorktreeLine {
            path: wire_path(&entry["path"]).unwrap_or_else(|| "?".into()),
            branch: entry["branch"]
                .as_str()
                .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b))
                .unwrap_or("detached")
                .to_owned(),
            dirty: entry["dirty"].as_str().unwrap_or("unknown").to_owned(),
            writer: entry["writer"].as_str().unwrap_or("unknown").to_owned(),
        })
        .collect()
}

/// Ignore a trailing partial record, but never treat it as a completed row.
fn parse_worktree_stream(bytes: &[u8]) -> Option<(Vec<WorktreeLine>, usize)> {
    let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
    let header = lines.next()?;
    if !header.ends_with(b"\n") {
        return None;
    }
    let total = serde_json::from_slice::<Value>(header)
        .ok()?
        .get("total")?
        .as_u64()?;
    let total = usize::try_from(total).ok()?;
    let mut entries = Vec::new();
    for line in lines {
        if !line.ends_with(b"\n") {
            break;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            break;
        };
        let Some(entry) = event.get("worktree") else {
            break;
        };
        if entries.len() >= total {
            break;
        }
        entries.push(entry.clone());
    }
    let skipped = total.saturating_sub(entries.len().max(1));
    Some((parse_worktrees(&Value::Array(entries)), skipped))
}

#[cfg(test)]
mod tests {

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn session_collection_keeps_lane_and_worktree_rows_after_deadline() {
        use super::*;
        use provenant_core::{TestClock, WallTime};
        use provenant_os::exec::{CapturedStream, ExecError, ExecOutcome};

        const ACTIVE: &str = concat!(
            "{\"total\":2,\"next\":null}\n",
            "{\"cursor\":2,\"lane\":{\"key\":{\"graph\":\"g\",\"node\":\"a\",\"attempt\":1},\"attempt_id\":\"a\",\"state\":\"running\"}}\n",
        );
        const SETTLED: &str = "{\"total\":0,\"next\":null}\n";
        const WORKTREES: &str = concat!(
            "{\"total\":3}\n",
            "{\"worktree\":{\"path\":\"/primary\"}}\n",
            "{\"worktree\":{\"path\":\"/lane\",\"branch\":\"refs/heads/lane\"}}\n",
        );

        /// Stands in for the inventory children. Each answers with its partial
        /// output and reports that its budget ran out, as a child stopped at
        /// its deadline does. Records the budget each child was given.
        #[derive(Default)]
        struct StoppedChildren(std::sync::Mutex<Vec<Duration>>);
        impl Executor for StoppedChildren {
            fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                self.0.lock().unwrap().push(options.timeout);
                let args: Vec<&str> = options.argv.iter().filter_map(|arg| arg.to_str()).collect();
                let stdout = if args.contains(&"--custody-stream") {
                    assert!(args.windows(2).any(|pair| pair == ["--session", "chair-a"]));
                    "{\"total\":2,\"next\":null}\n{\"cursor\":4,\"item\":null}\n"
                } else if args.contains(&"worktree") {
                    WORKTREES
                } else if args.contains(&"--all") {
                    SETTLED
                } else {
                    ACTIVE
                };
                Ok(ExecOutcome {
                    termination: Termination::Signal(15),
                    stdout: CapturedStream {
                        bytes: stdout.as_bytes().to_vec(),
                        total_bytes: stdout.len() as u64,
                        ..Default::default()
                    },
                    stderr: CapturedStream::default(),
                    timed_out: true,
                    drain_truncated: false,
                    overflow_stopped: false,
                    cancelled: false,
                    elapsed_micros: 0,
                })
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let clock = TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0));
        let executor = StoppedChildren::default();
        let cli = Cli {
            exe: PathBuf::from("provenant"),
            state_dir: None,
            cwd: temp.path(),
            executor: &executor,
            clock: &clock,
        };
        // The hook's two-second deadline less its rendering reserve, computed
        // from one base so no wall time reaches the collection itself.
        let start = Instant::now();
        let budget = crate::hooks::session_collection_deadline(start + Duration::from_secs(2))
            .duration_since(start);
        let deadline = cli.deadline_after(budget);
        let state = collect_with_cli(
            SessionState::default(),
            &cli,
            &Want {
                worktrees: true,
                settled_after_unix: 0,
                session: Some("chair-a".into()),
                project: None,
                scope: DigestScope::Project,
                scope_source: None,
            },
            deadline,
        );
        let digest = state.digest(provenant_workflow::session::DIGEST_LIMIT);
        assert_eq!(
            state.custody_more.as_deref(),
            Some("provenant status --mine --session 'chair-a' --cursor 4")
        );
        assert!(digest.contains("g/a#1"), "{digest}");
        assert!(digest.contains("/lane"), "{digest}");
        assert!(
            digest.contains("1 lane record was not inspected"),
            "{digest}"
        );
        assert!(
            digest.contains("1 worktree skipped during inventory"),
            "{digest}"
        );
        // Every child was given exactly the hook's collection budget, so the
        // partial digest is rendered inside the hook's own deadline.
        let budgets = executor.0.lock().unwrap();
        assert!(!budgets.is_empty());
        assert!(
            budgets.iter().all(|timeout| *timeout == budget),
            "{budgets:?}"
        );
        drop(budgets);
        let root = std::fs::canonicalize(temp.path()).unwrap();
        for name in ["home", "checkout", "state"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let mut inputs = provenant_core::RootInputs::new(root.join("home"), root.join("checkout"));
        inputs.state_dir = Some(root.join("state"));
        let roots = inputs
            .resolve(&provenant_os::fs::SystemPathResolver)
            .unwrap();
        let commands = CommandPrefix::default();
        let context = provenant_workflow::session::hook_context_with(
            &roots.state,
            provenant_core::ProjectId::from_bytes([7; 16]),
            provenant_workflow::session::HookEvent::SessionStart,
            &br#"{"hook_event_name":"SessionStart","session_id":"test-session"}"#[..],
            &provenant_os::clock::SystemClock::new(),
            provenant_core::DurationMicros::from_micros(1_000_000),
            provenant_workflow::session::Advice {
                digest: &digest,
                commands: &commands,
                client: None,
                in_lane: false,
            },
        );
        let output = String::from_utf8(context.stdout).unwrap();
        for text in [
            "g/a#1",
            "/lane",
            "1 lane record was not inspected",
            "1 worktree skipped during inventory",
        ] {
            assert!(output.contains(text), "{output}");
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn lane_collector_keeps_rows_when_child_times_out() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("lanes");
        std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' '{\"total\":3,\"next\":7}' '{\"cursor\":20,\"lane\":{\"key\":{\"graph\":\"g\",\"node\":\"a\",\"attempt\":1},\"attempt_id\":\"a\",\"state\":\"running\"}}'\n/bin/sleep 5\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let executor = SystemExecutor::new(1).unwrap();
        let cli = Cli {
            exe: script,
            state_dir: None,
            cwd: temp.path(),
            executor: &executor,
            clock: &SYSTEM_CLOCK,
        };
        let (lanes, next, skipped) = cli
            .lane_listing(cli.deadline_after(Duration::from_secs(1)), None)
            .unwrap();
        assert_eq!(lanes[0].id, "g/a#1");
        assert_eq!(next.as_deref(), Some("20"));
        assert_eq!(skipped, 2);
    }

    #[test]
    fn lane_stream_preserves_partial_page_and_resumes_after_last_record() {
        use super::*;
        let bytes = b"{\"total\":3,\"next\":7}\n{\"cursor\":20,\"lane\":{\"key\":{\"graph\":\"g\",\"node\":\"a\",\"attempt\":1},\"attempt_id\":\"a\",\"state\":\"running\"}}\n{\"cursor\":19";
        let (lanes, next, skipped) = parse_lane_stream(bytes, None).unwrap();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].id, "g/a#1");
        assert_eq!(next.as_deref(), Some("20"));
        assert_eq!(skipped, 2);
        let state = SessionState {
            active: lanes,
            active_more: next.map(|cursor| next_page(&cursor, false, &CommandPrefix::default())),
            active_skipped: skipped,
            ..Default::default()
        };
        let digest = state.digest(provenant_workflow::session::DIGEST_LIMIT);
        assert!(digest.contains("g/a#1"), "{digest}");
        assert!(
            digest.contains("2 lane records were not inspected"),
            "{digest}"
        );
        assert!(digest.contains("--cursor 20"), "{digest}");
        let (_, next, skipped) = parse_lane_stream(b"{\"total\":1,\"next\":null}\n", None).unwrap();
        assert_eq!(next.as_deref(), Some(""));
        assert_eq!(skipped, 1);
        let settled = b"{\"total\":2,\"next\":null}\n{\"cursor\":2,\"lane\":{\"state\":\"running\"}}\n{\"cursor\":1,\"lane\":{\"key\":{\"graph\":\"g\",\"node\":\"done\",\"attempt\":1},\"attempt_id\":\"done\",\"state\":\"failed\",\"finished_at\":\"2026-10-27T01:00:00Z\"}}\n";
        let (lanes, next, skipped) = parse_lane_stream(settled, Some(0)).unwrap();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].id, "g/done#1");
        assert_eq!(next, None);
        assert_eq!(skipped, 0);
        let unreadable = b"{\"total\":2,\"next\":null}\n{\"cursor\":2,\"lane\":{\"key\":{\"graph\":\"g\",\"node\":\"active\",\"attempt\":1},\"state\":\"unreadable\",\"terminal\":false}}\n{\"cursor\":1,\"lane\":{\"key\":{\"graph\":\"g\",\"node\":\"bad\",\"attempt\":1},\"state\":\"unreadable\",\"terminal\":true,\"reason\":\"bad record\"}}\n";
        let (lanes, _, _) = parse_lane_stream(unreadable, Some(0)).unwrap();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].state, "unreadable");
        assert_eq!(lanes[0].reason.as_deref(), Some("bad record"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn worktree_collector_keeps_rows_when_child_times_out() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("inventory");
        std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' '{\"total\":4}' '{\"worktree\":{\"path\":\"/primary\"}}' '{\"worktree\":{\"path\":\"/one\",\"branch\":\"refs/heads/one\"}}'\n/bin/sleep 5\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let executor = SystemExecutor::new(1).unwrap();
        let cli = Cli {
            exe: script,
            state_dir: None,
            cwd: temp.path(),
            executor: &executor,
            clock: &SYSTEM_CLOCK,
        };
        let (trees, skipped) = cli
            .worktree_listing(cli.deadline_after(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].path, "/one");
        assert_eq!(skipped, 2);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn custody_answer_written_before_the_deadline_survives_a_timeout() {
        use super::*;
        use provenant_os::exec::{CapturedStream, ExecError, ExecOutcome};

        struct KilledAfterAnswer;
        impl Executor for KilledAfterAnswer {
            fn execute(&self, _options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                let bytes = br#"{"status":"ok","data":{"items":[{"record":{"subject":"g/a#1","project":"p"},"presence":"unattended","mine":true}],"next":null}}"#;
                Ok(ExecOutcome {
                    termination: Termination::Signal(15),
                    stdout: CapturedStream {
                        bytes: bytes.to_vec(),
                        total_bytes: bytes.len() as u64,
                        ..Default::default()
                    },
                    stderr: CapturedStream::default(),
                    timed_out: true,
                    drain_truncated: false,
                    overflow_stopped: false,
                    cancelled: false,
                    elapsed_micros: 0,
                })
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let executor = KilledAfterAnswer;
        let cli = Cli {
            exe: PathBuf::from("provenant"),
            state_dir: None,
            cwd: temp.path(),
            executor: &executor,
            clock: &SYSTEM_CLOCK,
        };
        let data = cli
            .data(
                &["status", "--mine", "--limit", "100"],
                LISTING_TIME,
                cli.deadline_after(Duration::from_secs(1)),
            )
            .expect("a complete custody answer is kept even though the child was killed");
        assert_eq!(data["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            data["items"][0]["record"]["subject"].as_str(),
            Some("g/a#1")
        );
    }

    #[test]
    fn custody_stream_resumes_after_last_complete_inspected_row() {
        use super::*;
        let stream = b"{\"total\":3,\"next\":9}\n{\"cursor\":3,\"item\":{\"subject\":\"branch-a\",\"project\":\"p\",\"presence\":\"live\",\"mine\":true}}\n{\"cursor\":4,\"item\":null}\n{\"cursor\":5";
        let (items, next) = parse_custody_stream(stream).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].subject, "branch-a");
        assert_eq!(next.as_deref(), Some("4"));
        let (_, next) = parse_custody_stream(b"{\"total\":1,\"next\":null}\n").unwrap();
        assert_eq!(next.as_deref(), Some(""));
        assert_eq!(
            crate::custody::custody_page_command(Some("chair-a"), Some(4)),
            "status --mine --session 'chair-a' --cursor 4"
        );
        assert_eq!(
            crate::custody::custody_page_command(Some("chair-a"), None),
            "status --mine --session 'chair-a'"
        );
    }

    #[test]
    fn worktree_stream_keeps_completed_rows_and_counts_skipped() {
        use super::*;
        let stream = b"{\"total\":4}\n{\"worktree\":{\"path\":\"/primary\"}}\n{\"worktree\":{\"path\":\"/one\",\"branch\":\"refs/heads/one\",\"dirty\":\"clean\",\"writer\":\"free\"}}\n{\"worktree\":{\"path\":\"/incomplete\"";
        let (trees, skipped) = parse_worktree_stream(stream).unwrap();
        assert_eq!(skipped, 2);
        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].path, "/one");
        let state = SessionState {
            worktrees: trees,
            worktrees_skipped: skipped,
            active: vec![LaneLine {
                id: "run/task/attempt".into(),
                state: "running".into(),
                route: "fixture".into(),
                worktree: None,
                branch: None,
                reason: None,
            }],
            ..Default::default()
        };
        let digest = state.digest(provenant_workflow::session::DIGEST_LIMIT);
        assert!(digest.contains("/one"), "{digest}");
        assert!(digest.contains("run/task/attempt"), "{digest}");
        assert!(
            digest.contains("2 worktrees skipped during inventory"),
            "{digest}"
        );
        let single = SessionState {
            worktrees_skipped: 1,
            ..Default::default()
        };
        assert!(
            single
                .digest(provenant_workflow::session::DIGEST_LIMIT)
                .contains("1 worktree skipped during inventory")
        );
        assert!(parse_worktree_stream(b"{\"total\":4}").is_none());
        let (empty, skipped) = parse_worktree_stream(b"{\"total\":4}\n").unwrap();
        assert!(empty.is_empty());
        assert_eq!(skipped, 3);
    }

    #[test]
    fn shared_cli_setup_failure_marks_each_requested_source() {
        use super::*;
        let want = Want {
            worktrees: true,
            settled_after_unix: 0,
            session: None,
            project: None,
            scope: DigestScope::Project,
            scope_source: None,
        };
        let mut state = SessionState::default();
        unavailable_sources(&mut state, &want, "executable unavailable".into());

        let names: Vec<_> = state
            .unavailable
            .iter()
            .map(|unavailable| unavailable.source.as_str())
            .collect();
        assert_eq!(names, ["lanes", "worktrees"]);
        let digest = state.digest(provenant_workflow::session::DIGEST_LIMIT);
        assert!(digest.contains("lanes unavailable: executable unavailable"));
        assert!(digest.contains("worktrees unavailable: executable unavailable"));
    }

    #[test]
    fn lanes_degrade_when_fields_are_absent() {
        use super::*;
        use serde_json::json;
        let data = json!({"lanes":[
            {"key":{"graph":"g","node":"a","attempt":1},"attempt_id":"a","state":"running",
             "applied_route":{"model":"m"}, "worktree":{"kind":"path","root":"/","relative":{"path":"w/x"}}},
            {"key":{"graph":"g","node":"b","attempt":1},"attempt_id":"b","state":"queued",
             "requested_route":{"kind":"named","name":"utility"}}
        ],"next_cursor":"7"});
        let (lanes, next) = parse_lanes(&data, None);
        assert_eq!(next.as_deref(), Some("7"));
        assert_eq!(lanes[0].id, "g/a#1");
        assert_eq!(lanes[0].route, "m");
        assert_eq!(lanes[0].worktree.as_deref(), Some("/w/x"));
        assert_eq!(lanes[1].route, "utility");
        assert_eq!(lanes[1].worktree, None);
    }

    #[test]
    fn settled_lanes_need_a_finish_after_the_baseline() {
        use super::*;
        use serde_json::json;
        let outcome = |outcome| serde_json::to_value(outcome).unwrap();
        let data = json!({"lanes":[
            {"key":{"graph":"g","node":"new","attempt":1},"attempt_id":"new","state":outcome(provenant_records::run::Outcome::Failed),"reason":"boom","finished_at":"2026-10-27T01:00:00Z"},
            {"key":{"graph":"g","node":"old","attempt":1},"attempt_id":"old","state":outcome(provenant_records::run::Outcome::Succeeded),"finished_at":"2026-10-27T00:00:00Z"},
            {"key":{"graph":"g","node":"no_finish","attempt":1},"attempt_id":"no-finish","state":outcome(provenant_records::run::Outcome::Lost)},
            {"key":{"graph":"g","node":"active","attempt":1},"attempt_id":"active","state":"running"}
        ],"next_cursor":null});
        let after = "2026-10-27T00:30:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second();
        let (lanes, _) = parse_lanes(&data, Some(after));
        let identities: std::collections::BTreeSet<_> =
            lanes.iter().map(|lane| lane.id.as_str()).collect();
        assert_eq!(identities, ["g/new#1"].into());
        let recent = lanes.iter().find(|lane| lane.id == "g/new#1").unwrap();
        assert_eq!(recent.reason.as_deref(), Some("boom"));
    }

    #[test]
    fn a_truncated_settled_listing_says_so_and_names_the_next_page() {
        use super::*;
        use provenant_workflow::session::SessionState;
        use serde_json::json;
        // More than a page of lanes: the settled listing is newest-queued
        // first, so a lane on a later page can still have finished recently.
        let data = json!({"lanes":[
            {"key":{"graph":"g","node":"a","attempt":1},"attempt_id":"a","state":"failed","finished_at":"2026-10-27T01:00:00Z"}
        ],"next_cursor":"1042"});
        let (lanes, next) = parse_lanes(&data, Some(0));
        let cwd = Path::new("/work");
        let commands = |state_dir| CommandPrefix::new(state_dir, cwd);
        let command = next_page(&next.unwrap_or_default(), true, &commands(None));
        assert!(
            command.starts_with("provenant status --session-stream --all --limit 100"),
            "{command}"
        );
        assert!(command.ends_with("--cursor 1042"), "{command}");
        assert_eq!(
            next_page("1; rm -rf /", false, &commands(None)),
            "provenant status --session-stream --limit 100 --cursor 1"
        );
        // A non-default state directory is repeated, safely quoted.
        let custom = next_page("7", false, &commands(Some(Path::new("/s/it's here"))));
        assert_eq!(
            custom,
            "provenant --state-dir '/s/it'\\''s here' status --session-stream --limit 100 --cursor 7"
        );
        // A relative one is made absolute against the collector's directory.
        assert_eq!(
            next_page("7", false, &commands(Some(Path::new("rel/state")))),
            "provenant --state-dir '/work/rel/state' status --session-stream --limit 100 --cursor 7"
        );
        // Control characters and non-UTF-8 bytes give a note, never a command.
        use std::os::unix::ffi::OsStrExt;
        for bad in [
            Path::new("/s/a\nb"),
            Path::new(std::ffi::OsStr::from_bytes(b"/s/\xff")),
        ] {
            let note = next_page("7", false, &commands(Some(bad)));
            assert!(
                note.starts_with(
                    "page with: provenant status --session-stream --limit 100 --cursor 7 and"
                ) && note.contains("--state-dir this hook used")
                    && !note.contains("/s/"),
                "{note}"
            );
        }
        let state = SessionState {
            settled: lanes,
            settled_more: Some(command),
            ..Default::default()
        };
        let digest = state.digest(provenant_workflow::session::DIGEST_LIMIT);
        assert!(
            digest.contains("settled since the last chair save (1+)"),
            "{digest}"
        );
        assert!(
            digest.contains("this count is partial; run `provenant status --session-stream --all"),
            "{digest}"
        );
        // A complete listing shows a plain count and no note.
        let complete = SessionState::default().digest(provenant_workflow::session::DIGEST_LIMIT);
        assert!(
            !complete.contains("partial") && !complete.contains("(0+)"),
            "{complete}"
        );
    }

    #[test]
    fn worktrees_skip_the_primary_and_strip_the_ref_prefix() {
        use super::*;
        use serde_json::json;
        let data = json!([
            {"path":"/p","branch":"refs/heads/main","dirty":"clean","writer":"live"},
            {"path":{"root":"/","relative":{"path":"p/.worktrees/a"}},"branch":"refs/heads/feat/a","dirty":"dirty","writer":"free"}
        ]);
        let list = parse_worktrees(&data);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].branch, "feat/a");
        assert_eq!(list[0].path, "/p/.worktrees/a");
    }
}
