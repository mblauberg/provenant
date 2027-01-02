//! Native hook transports. No ordinary envelope, runtime stdin persistence or provider launch.
use crate::hook_diagnostics::{Failure, diagnostic};
use provenant_cli::{GitHook, Globals, Hook, hooks::Handler};
use provenant_confinement::{
    UtilityBudget, UtilityRuntime,
    push::{PushContext, PushUpdate},
};
use provenant_core::{CancelToken, Clock, GitOid, WaitBudget};
use provenant_os::{clock::SystemClock, exec::SystemExecutor, sys::hook_io};
use provenant_records::{
    Harness, HookAction, HookProtocol,
    warning::{Warning, warn},
};
use provenant_workflow::session::{DigestScope, HookEvent, HostSessionId};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};
const INPUT_CAP: usize = 1024 * 1024;
/// Leave time for child termination, assembling the digest and writing the hook
// response after an inventory reaches its own deadline.
const SESSION_FINISH_RESERVE: Duration = Duration::from_secs(1);

pub(crate) fn session_collection_deadline(deadline: Instant) -> Instant {
    deadline
        .checked_sub(SESSION_FINISH_RESERVE)
        .unwrap_or(deadline)
}

/// One local budget for the whole hook, below the timeout written into the
/// installed registration. The setting and its layer are read once and carried
/// into the overrun warning and its durable diagnostic.
struct HookBudget {
    deadline: Instant,
    duration: Duration,
    timeout_secs: u64,
    source: String,
}

#[allow(clippy::disallowed_methods)]
fn local_budget(globals: &Globals, started: Instant) -> HookBudget {
    let resolved = crate::roots::resolve(
        globals,
        crate::roots::Workspace::Directory,
        crate::roots::Product::Optional,
    );
    let config = resolved
        .map_err(|error| error.to_string())
        .and_then(|resolved| {
            provenant_cli::config_reads::show_for(&resolved.roots, "hook")
                .map_err(|error| error.to_string())
        });
    let (timeout_secs, source) = match config {
        Ok(read) => (
            read.domains.hooks.timeout_secs,
            provenant_cli::config_reads::setting_source(
                &read.origins,
                "domains.hooks.timeout_secs",
            ),
        ),
        Err(error) => (
            provenant_config::DEFAULT_HOOK_TIMEOUT_SECS,
            format!("compiled defaults (domains.hooks.timeout_secs); config unavailable: {error}"),
        ),
    };
    let duration = provenant_config::hook_budget(timeout_secs);
    HookBudget {
        deadline: started + duration,
        duration,
        timeout_secs,
        source,
    }
}
type Error = Box<dyn std::error::Error>;

#[derive(Deserialize, serde::Serialize)]
struct AdvisoryInput {
    hook_event_name: String,
    #[serde(alias = "conversation_id")]
    session_id: String,
    cwd: PathBuf,
    source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_path: Option<String>,
}

/// Whether the host marked this hook as running inside a native subagent. A
/// subagent has its own task prompt and must not receive the chair's checkpoint,
/// custody or handoff text. Lanes are excluded earlier by `in_lane`; these
/// payload markers cover subagents the host launches outside a lane. `agent_type`
/// is deliberately excluded: Claude Code also sets it for top-level `--agent`
/// sessions. Present and non-empty is the claim, so an empty marker is not
/// treated as a subagent.
pub(crate) fn hook_marks_subagent(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    // `agent_id` identifies a subagent or teammate. A separate transcript path
    // also unambiguously identifies subagent context when the host provides it.
    ["agent_id", "agent_transcript_path"]
        .into_iter()
        .any(|key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        })
}

// Hook I/O and local work are constrained by real monotonic deadlines.
#[allow(clippy::disallowed_methods)]
pub fn run(hook: Hook, globals: &Globals) -> u8 {
    let started = Instant::now();
    let Some(spec) = hook.spec() else {
        Failure::new(globals.state_dir.as_deref(), "unknown", None, started)
            .note("hook skipped: adapter or handler was not recognised");
        return 0;
    };
    let failure = Failure::new(
        globals.state_dir.as_deref(),
        spec.action.map_or("unknown", HookAction::command),
        Some(spec.event),
        started,
    );
    // These hooks report or mutate the chair's interactive session. A Fabric
    // worker has its own task prompt and reports through lane state, so do not
    // ask it to save or restore the chair's checkpoint; nor does a run started
    // for one prompt, which has no chair. Resolve once here so every provider
    // gets the same boundary.
    if is_chair_session_handler(spec.handler)
        && (provenant_cli::fabric::in_lane() || one_prompt_host(spec.client))
    {
        return 0;
    }
    let budget = local_budget(globals, started);
    let deadline = budget.deadline;
    let action = spec.action.map_or("unknown", HookAction::command);
    let client = spec.client;
    let status = match spec.handler {
        Handler::ChairPrompt => crate::chair::hook(false, globals, deadline),
        Handler::ChairStart => {
            let status = crate::chair::hook(true, globals, deadline);
            crate::usage::ingest_after_chair_hook(globals);
            status
        }
        Handler::ChairStop => {
            // Queue only. The detached worker owns every transcript read, so a
            // 200 MB set cannot hold this hook past its budget.
            crate::usage::ingest_after_chair_hook(globals);
            0
        }
        Handler::PreCompact => advisory(
            Moment::PreCompact,
            globals,
            deadline,
            &failure,
            client,
            spec.event,
            spec.protocol,
        ),
        Handler::Compact => advisory(
            Moment::Compact,
            globals,
            deadline,
            &failure,
            client,
            spec.event,
            spec.protocol,
        ),
        Handler::SessionStart => advisory(
            Moment::Restart,
            globals,
            deadline,
            &failure,
            client,
            spec.event,
            spec.protocol,
        ),
        Handler::Stop => advisory(
            Moment::Stop,
            globals,
            deadline,
            &failure,
            client,
            spec.event,
            spec.protocol,
        ),
        Handler::WorktreeCreate => crate::hook_worktree::create(globals),
        Handler::WorktreeRemove => crate::hook_worktree::remove(globals),
        Handler::PrePush => {
            let Hook::Git(GitHook::PrePush { remote, .. }) = hook else {
                diagnostic("pre-push: skipped: hook invocation was not a Git pre-push event");
                return 0;
            };
            match pre_push(&remote, globals, deadline) {
                Ok(()) => 0,
                Err(error) => {
                    diagnostic(&format!("pre-push: refused: {error}"));
                    1
                }
            }
        }
    };
    let elapsed = started.elapsed();
    if elapsed > budget.duration {
        let overrun = elapsed - budget.duration;
        let message = format!(
            "{action} hook exceeded its local budget by {} ms; the budget is {}% of the {} s installed timeout from {}",
            overrun.as_millis(),
            provenant_config::HOOK_BUDGET_PERCENT,
            budget.timeout_secs,
            budget.source
        );
        warn(
            Warning::new(
                provenant_records::warning::HOOK_BUDGET_OVERRUN,
                message.clone(),
                provenant_records::warning::detected_source(
                    provenant_records::warning::HOOK_BUDGET_OVERRUN,
                ),
            )
            .subject(action),
        );
        failure.record_overrun(
            &format!("hook deadline exceeded by {} ms", overrun.as_millis()),
            budget.duration,
            overrun,
            &budget.source,
        );
    }
    status
}
/// Whether the harness running this hook was plainly started for one prompt. No
/// hook payload says so, and nested sessions inherit the environment, so this
/// reads the host process's own arguments. Hosts start a hook directly or through
/// a shell. Any other process on the way up may be this session's own host under
/// a name we do not know, so the search stops there and the hooks stay.
/// Spec: docs/specs/workflow.md#sessions
fn one_prompt_host(client: Option<Harness>) -> bool {
    use provenant_supervisor::census::{
        ProcessObservation, ProcessObserver, SystemProcessObserver, current_process,
        process_arguments,
    };
    let Some(client) = client else {
        return false;
    };
    let mut process = current_process();
    while let ProcessObservation::Present(fact) = process {
        let Some(arguments) = process_arguments(fact.parent_pid) else {
            return false;
        };
        if let Some(answer) = starts_one_prompt(client, &arguments) {
            return answer;
        }
        if !is_shell_command(&arguments) {
            return false;
        }
        process = SystemProcessObserver.observe_topology(fact.parent_pid);
    }
    false
}

/// Whether `arguments` are a known shell running a `-c` command, as hosts start
/// hooks. A shell running a script is not one: the script may be a host.
fn is_shell_command(arguments: &[Vec<u8>]) -> bool {
    const SHELLS: [&[u8]; 6] = [b"sh", b"bash", b"zsh", b"dash", b"ksh", b"fish"];
    let Some((program, options)) = arguments.split_first() else {
        return false;
    };
    program
        .rsplit(|byte| *byte == b'/')
        .next()
        .is_some_and(|name| SHELLS.contains(&name))
        && options
            .iter()
            .take_while(|option| option.starts_with(b"-") && !option.starts_with(b"--"))
            .any(|option| option.ends_with(b"c"))
}

/// None when `arguments` do not start `client`, directly or as a script. Only
/// the first argument after the program counts: reading past an option would
/// mean guessing whether it takes a value.
fn starts_one_prompt(client: Harness, arguments: &[Vec<u8>]) -> Option<bool> {
    let spec = client.spec();
    let binary = spec.identity.binary.as_bytes();
    let program = arguments
        .iter()
        .take(2)
        .position(|argument| argument.rsplit(|byte| *byte == b'/').next() == Some(binary))?;
    let first = arguments.get(program + 1);
    let marks = spec
        .install
        .map_or(&[][..], |install| install.one_prompt_args);
    Some(first.is_some_and(|first| marks.iter().any(|mark| mark.as_bytes() == first)))
}
fn is_chair_session_handler(handler: Handler) -> bool {
    matches!(
        handler,
        Handler::ChairPrompt
            | Handler::ChairStart
            | Handler::ChairStop
            | Handler::SessionStart
            | Handler::PreCompact
            | Handler::Compact
            | Handler::Stop
    )
}
fn single_workspace_path(value: &serde_json::Value, key: &str) -> Option<String> {
    let paths = value.get(key)?.as_array()?;
    let [path] = paths.as_slice() else {
        return None;
    };
    path.as_str().map(str::to_owned)
}

fn optional_input_string(value: &serde_json::Value, key: &str) -> Option<Option<String>> {
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Some(None),
        Some(value) => Some(Some(value.as_str()?.to_owned())),
    }
}

// Advisory work is abandoned when its real-time host deadline expires.
#[allow(clippy::disallowed_methods)]
fn advisory(
    moment: Moment,
    globals: &Globals,
    deadline: Instant,
    failure: &Failure<'_>,
    client: Option<provenant_records::Harness>,
    event_name: &str,
    protocol: Option<HookProtocol>,
) -> u8 {
    // The single local budget is already shorter than the installed timeout.
    let input = match hook_io::read_stdin(INPUT_CAP, deadline) {
        Ok(bytes) => bytes,
        Err(_) => {
            failure.note("checkpoint unavailable: bounded-input error");
            return 0;
        }
    };
    // A native subagent gets no checkpoint or custody text on any advisory
    // event, including SessionStart after compaction.
    if hook_marks_subagent(&input) {
        return 0;
    }
    let parsed = normalise_advisory_input(&input, moment, event_name, protocol);
    let Some(host) = parsed else {
        failure.note("checkpoint unavailable: invalid hook input");
        return 0;
    };
    let selected = Globals {
        state_dir: globals.state_dir.clone(),
        project: globals.project.clone(),
        ..Default::default()
    };
    // The work can be abandoned at the local deadline. Its only publication is
    // the checkpoint's atomic replacement under the checkpoint lock, which a
    // process exit mid-way leaves complete. No stdin reader or child custody is
    // transferred to this thread, and its children carry their own timeouts.
    let (tx, rx) = mpsc::sync_channel(1);
    let collection_deadline = session_collection_deadline(deadline);
    let spawned = std::thread::Builder::new()
        .name("checkpoint-hook".into())
        .spawn(move || {
            let result = checkpoint(
                moment,
                &selected,
                &host.cwd,
                &host,
                collection_deadline,
                client,
            )
            .map_err(|_| ());
            let _ = tx.send(result);
        });
    if spawned.is_err() {
        failure.note("checkpoint unavailable: local reader unavailable");
        return 0;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(Ok(context)) => {
            diagnostic(&context.diagnostic);
            match provider_advisory_output(&context.stdout, moment, protocol, client) {
                Some(output) if output.len() > 8192 => {
                    diagnostic("checkpoint response exceeded the native hook output limit");
                }
                Some(output) if !output.is_empty() => {
                    if hook_io::write_stdout(&output, deadline).is_err() {
                        diagnostic("checkpoint response could not be written to the native hook");
                    }
                }
                Some(_) => {}
                None => diagnostic("checkpoint response could not be normalized for this provider"),
            }
        }
        _ => {
            failure.note("checkpoint unavailable: state unavailable or local deadline exceeded");
        }
    }
    0
}

fn provider_advisory_output(
    output: &[u8],
    moment: Moment,
    protocol: Option<HookProtocol>,
    client: Option<Harness>,
) -> Option<Vec<u8>> {
    if moment == Moment::PreCompact {
        let support = client.and_then(|client| {
            client
                .spec()
                .install
                .map(|install| install.native.precompact_context)
        });
        return match support {
            Some(declaration)
                if declaration.value
                    && matches!(
                        protocol,
                        Some(HookProtocol::CommandGroups { .. } | HookProtocol::OpenCodePlugin)
                    ) =>
            {
                Some(output.to_vec())
            }
            Some(declaration) if declaration.value => {
                diagnostic(
                    "checkpoint guidance unavailable: preCompact response format is undeclared",
                );
                Some(Vec::new())
            }
            Some(declaration) => {
                let reason = declaration.reason;
                let source = declaration.source;
                let message = format!(
                    "Provenant cannot inject pre-compaction guidance into the model context: {reason} (source: {source})"
                );
                diagnostic(&message);
                let response = match protocol {
                    Some(HookProtocol::CommandGroups { .. }) => {
                        serde_json::json!({"systemMessage": message})
                    }
                    Some(HookProtocol::CursorCommands { .. }) => {
                        serde_json::json!({"user_message": message})
                    }
                    _ => return Some(Vec::new()),
                };
                hook_json_line(&response)
            }
            None => {
                diagnostic(
                    "checkpoint guidance unavailable: preCompact context capability is undeclared",
                );
                Some(Vec::new())
            }
        };
    }
    if output.is_empty() || moment == Moment::Stop {
        return Some(Vec::new());
    }
    match protocol {
        Some(HookProtocol::NamedGroups { .. }) => {
            let context = hook_additional_context(output)?;
            hook_json_line(&serde_json::json!({
                "injectSteps": [{"systemMessage": {"systemMessage": context}}]
            }))
        }
        Some(HookProtocol::CursorCommands { .. }) => match moment {
            Moment::Restart | Moment::Compact => {
                let context = hook_additional_context(output)?;
                hook_json_line(&serde_json::json!({
                    "additional_context": context
                }))
            }
            Moment::PreCompact | Moment::Stop => Some(Vec::new()),
        },
        // The OpenCode plugin bridge consumes the common hook response and
        // maps it to the plugin API's mutable context/compaction event.
        _ => Some(output.to_vec()),
    }
}

fn hook_json_line(value: &serde_json::Value) -> Option<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

fn hook_additional_context(output: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(output).ok()?;
    value
        .pointer("/hookSpecificOutput/additionalContext")?
        .as_str()
        .map(str::to_owned)
}

fn normalise_advisory_input(
    bytes: &[u8],
    moment: Moment,
    event_name: &str,
    protocol: Option<HookProtocol>,
) -> Option<AdvisoryInput> {
    let mut host = if matches!(protocol, Some(HookProtocol::NamedGroups { .. })) {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        if value
            .get("hook_event_name")
            .map(|event| event.as_str() != Some(event_name))
            .unwrap_or(false)
        {
            return None;
        }
        Some(AdvisoryInput {
            // Antigravity's documented lifecycle payload has no event field;
            // the resolved hook declaration supplies the native event.
            hook_event_name: moment.event_name().into(),
            session_id: value.get("conversationId")?.as_str()?.to_owned(),
            cwd: single_workspace_path(&value, "workspacePaths")?.into(),
            source: optional_input_string(&value, "source")?,
            transcript_path: optional_input_string(&value, "transcriptPath")?,
        })
    } else if matches!(protocol, Some(HookProtocol::CursorCommands { .. })) {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        if value.get("hook_event_name")?.as_str()? != event_name {
            return None;
        }
        let session_id = value
            .get("session_id")
            .or_else(|| value.get("conversation_id"))?
            .as_str()?
            .to_owned();
        let cwd = match value.get("cwd") {
            Some(cwd) => cwd.as_str()?.to_owned(),
            None => single_workspace_path(&value, "workspace_roots")?,
        };
        Some(AdvisoryInput {
            hook_event_name: moment.event_name().into(),
            session_id,
            cwd: cwd.into(),
            source: optional_input_string(&value, "source")?,
            transcript_path: optional_input_string(&value, "transcript_path")?,
        })
    } else {
        let mut host: AdvisoryInput = serde_json::from_slice(bytes).ok()?;
        if host.hook_event_name != event_name {
            return None;
        }
        host.hook_event_name = moment.event_name().into();
        Some(host)
    }?;

    if !host.cwd.is_absolute()
        || HostSessionId::parse(&host.session_id).is_err()
        || !moment.accepts(host.source.as_deref())
    {
        return None;
    }
    host.hook_event_name = moment.event_name().into();
    Some(host)
}
/// What a hook does with the session checkpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Moment {
    /// SessionStart after compaction: checkpoint plus a fresh state digest.
    Compact,
    /// SessionStart on startup, resume or clear: the same report.
    Restart,
    /// Before compaction: save the current state into the checkpoint.
    PreCompact,
    /// Turn end: refresh an existing checkpoint's state, at most every few minutes.
    Stop,
}
impl Moment {
    fn event_name(self) -> &'static str {
        match self {
            Self::Compact | Self::Restart => "SessionStart",
            Self::PreCompact => "PreCompact",
            Self::Stop => "Stop",
        }
    }
    fn accepts(self, source: Option<&str>) -> bool {
        match self {
            // The resolved command already identifies the semantic action;
            // source is supplemental metadata and some native protocols omit it.
            Self::Compact => source.is_none_or(|source| source == "compact"),
            Self::Restart => source.is_none_or(|source| {
                matches!(source, "startup" | "resume" | "clear" | "compact" | "fork")
            }),
            Self::PreCompact | Self::Stop => true,
        }
    }
    fn event(self) -> HookEvent {
        match self {
            Self::Compact | Self::Restart => HookEvent::SessionStart,
            Self::PreCompact | Self::Stop => HookEvent::PreCompact,
        }
    }
}
/// Longest quiet gap before the Stop hook refreshes a checkpoint's state.
const STOP_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Settled lanes reported when no checkpoint dates the report.
const NO_CHECKPOINT_WINDOW: i64 = 24 * 60 * 60;

fn project_id(
    globals: &Globals,
    cwd: &Path,
) -> Result<(provenant_core::Roots, PathBuf, provenant_core::ProjectId), Error> {
    let project = std::fs::canonicalize(cwd)?;
    if let Some(selected) = &globals.project
        && std::fs::canonicalize(selected)? != project
    {
        return Err("hook project differs from cwd".into());
    }
    if !project.is_dir() {
        return Err("hook cwd unavailable".into());
    }
    let resolved = crate::roots::resolve(
        globals,
        crate::roots::Workspace::At(&project),
        crate::roots::Product::Required,
    )?;
    let roots = resolved.roots;
    let id = with_git(
        roots.state.as_path(),
        |runtime, executor, budget, cancel| {
            let location = runtime
                .project_location(executor, &project, budget, cancel)?
                .location;
            let binding =
                provenant_config::lookup_project(&roots, &location)?.ok_or("project not bound")?;
            Ok(binding.project_id())
        },
    )?;
    Ok((roots, resolved.home, id))
}
#[allow(clippy::disallowed_methods)] // The hook must reserve wall time for its response.
fn checkpoint(
    moment: Moment,
    globals: &Globals,
    cwd: &Path,
    host: &AdvisoryInput,
    deadline: Instant,
    client: Option<provenant_records::Harness>,
) -> Result<provenant_workflow::session::HookContext, Error> {
    use provenant_workflow::session;
    let (roots, home, project) = project_id(globals, cwd)?;
    let (scope, scope_source) = digest_scope(&roots);
    let input = serde_json::to_vec(host)?;
    let store = session::SessionStore::new(
        roots.state.clone(),
        project,
        HostSessionId::parse(&host.session_id)?,
    );
    let clock = SystemClock::new();
    let wall = clock.wall_now()?.as_micros() / 1_000_000;
    // Lane sessions only report; they never write state into a checkpoint.
    let in_lane = provenant_cli::fabric::in_lane();
    let current = store.read().ok().flatten();
    let mut digest = String::new();
    match moment {
        Moment::Compact | Moment::Restart if !in_lane => {
            let baseline = current.as_ref().map(session::baseline);
            let want = crate::hook_state::Want {
                worktrees: true,
                settled_after_unix: baseline
                    .as_ref()
                    .map_or(wall - NO_CHECKPOINT_WINDOW, |b| b.chair_saved_unix),
                session: Some(host.session_id.clone()),
                project: Some(project.to_string()),
                scope,
                scope_source: scope_source.clone(),
            };
            let state = crate::hook_state::collect(globals, cwd, &want, deadline);
            digest = state.digest(session::DIGEST_LIMIT);
        }
        Moment::PreCompact | Moment::Stop if !in_lane => {
            // Quiet means neither the chair's checkpoint nor the last autosave
            // changed within the interval.
            let last = [
                current.as_ref().map(|checkpoint| checkpoint.modified_at),
                store.read_autosave().ok().flatten().map(|a| a.modified_at),
            ]
            .into_iter()
            .flatten()
            .map(|at| at.as_micros() / 1_000_000)
            .max();
            let quiet = current.is_some()
                && last.is_some_and(|modified| {
                    wall < modified || wall - modified >= STOP_INTERVAL.as_secs() as i64
                });
            // A turn ends often: refresh only a checkpoint that exists and has
            // been quiet. Compaction may create the first one.
            if moment == Moment::PreCompact || quiet {
                match autosave(
                    &store,
                    globals,
                    cwd,
                    current.as_ref(),
                    &host.session_id,
                    wall,
                    &clock,
                    deadline,
                    scope,
                    scope_source.clone(),
                    project.to_string(),
                ) {
                    Ok(note) => diagnostic(&note),
                    Err(error) => diagnostic(&format!(
                        "checkpoint state not auto-saved: {}",
                        session::clean(&error.to_string(), 160)
                    )),
                }
            }
        }
        _ => {}
    }
    append_session_warning(&mut digest, moment, in_lane, || {
        (Instant::now() < deadline)
            .then(|| crate::disk_guard::session_warning(roots.state.as_path(), &home, cwd))
            .flatten()
    });
    if moment == Moment::Stop {
        return Ok(session::HookContext {
            session_id: None,
            status: session::CheckpointStatus::Present,
            needs_saving: false,
            diagnostic: String::new(),
            stdout: Vec::new(),
        });
    }
    Ok(session::hook_context_with(
        &roots.state,
        project,
        moment.event(),
        input.as_slice(),
        &clock,
        session::CHECKPOINT_MAX_AGE,
        session::Advice {
            digest: &digest,
            commands: &crate::output::command_prefix(globals, cwd),
            client,
            in_lane,
        },
    ))
}

fn append_session_warning(
    digest: &mut String,
    moment: Moment,
    in_lane: bool,
    observe: impl FnOnce() -> Option<String>,
) {
    if !in_lane
        && matches!(moment, Moment::Compact | Moment::Restart)
        && let Some(warning) = observe()
    {
        if !digest.is_empty() {
            digest.push('\n');
        }
        digest.push_str(&warning);
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod disk_warning_tests {
    #[test]
    fn only_the_first_argument_marks_a_one_prompt_run() {
        use provenant_records::Harness;
        for (harness, line, expected) in [
            (Harness::Codex, "codex exec --json task", Some(true)),
            (Harness::Codex, "node /opt/codex review", Some(true)),
            (Harness::Codex, "codex", Some(false)),
            (Harness::Codex, "codex resume review", Some(false)),
            (Harness::Codex, "codex --search exec", Some(false)),
            (Harness::Codex, "codex -C exec", Some(false)),
            (Harness::Codex, "sh -c codex exec", None),
            (Harness::Claude, "/opt/claude -p task", Some(true)),
            (Harness::Claude, "claude --resume -p", Some(false)),
            (Harness::Agy, "agy --print task", Some(true)),
            (Harness::Agy, "agy --print-timeout 9s", Some(false)),
            (Harness::Opencode, "opencode run task", Some(false)),
        ] {
            let arguments: Vec<Vec<u8>> = line.split(' ').map(|word| word.into()).collect();
            assert_eq!(
                super::starts_one_prompt(harness, &arguments),
                expected,
                "{line}"
            );
        }
    }

    #[test]
    fn only_a_shell_running_a_command_is_looked_past() {
        for (line, expected) in [
            ("/bin/sh -c hook", true),
            ("zsh -lc hook", true),
            ("bash -l -c hook", true),
            ("sh /opt/other-codex", false),
            ("bash --norc script", false),
            ("-zsh", false),
            ("other-codex -c hook", false),
            ("", false),
        ] {
            let arguments: Vec<Vec<u8>> = line.split(' ').map(|word| word.into()).collect();
            assert_eq!(super::is_shell_command(&arguments), expected, "{line}");
        }
    }

    #[test]
    fn native_subagent_markers_abstain_from_chair_advisories() {
        for marker in ["agent_id", "agent_transcript_path"] {
            let input = format!(r#"{{"{marker}":"agent","hook_event_name":"SessionStart"}}"#);
            assert!(super::hook_marks_subagent(input.as_bytes()), "{marker}");
        }
        assert!(!super::hook_marks_subagent(
            br#"{"hook_event_name":"SessionStart"}"#
        ));
    }

    #[allow(unused_imports)] // Also included by the harness=false worktree driver.
    use super::{Moment, append_session_warning};

    #[test]
    fn session_warning_is_only_added_for_chair_starts() {
        for moment in [Moment::Restart, Moment::Compact] {
            let mut digest = String::from("state");
            append_session_warning(&mut digest, moment, false, || None);
            assert_eq!(digest, "state");
            append_session_warning(&mut digest, moment, false, || {
                Some("Disk pressure: low".into())
            });
            assert_eq!(digest, "state\nDisk pressure: low");
        }
        for (moment, lane) in [
            (Moment::Restart, true),
            (Moment::Compact, true),
            (Moment::PreCompact, false),
            (Moment::Stop, false),
        ] {
            let mut digest = String::new();
            let observed = std::cell::Cell::new(false);
            append_session_warning(&mut digest, moment, lane, || {
                observed.set(true);
                None
            });
            assert!(digest.is_empty());
            assert!(!observed.get());
        }
    }
}
/// Collect state and save it to the hook-owned file beside the checkpoint.
#[allow(clippy::too_many_arguments)]
fn autosave(
    store: &provenant_workflow::session::SessionStore,
    globals: &Globals,
    cwd: &Path,
    current: Option<&provenant_workflow::session::Checkpoint>,
    session_id: &str,
    wall: i64,
    clock: &SystemClock,
    deadline: Instant,
    scope: DigestScope,
    scope_source: Option<String>,
    project: String,
) -> Result<String, Error> {
    use provenant_workflow::session;
    let baseline = current.map(session::baseline);
    let want = crate::hook_state::Want {
        worktrees: true,
        settled_after_unix: baseline.as_ref().map_or(wall, |b| b.chair_saved_unix),
        session: Some(session_id.to_owned()),
        project: Some(project),
        scope,
        scope_source,
    };
    let state = crate::hook_state::collect(globals, cwd, &want, deadline);
    let stamp = String::from(clock.wall_now()?);
    // The chair's checkpoint is never written here: the state goes to the
    // hook-owned file beside it.
    store.write_autosave(
        state.document(&stamp, session::BLOCK_LIMIT).as_bytes(),
        WaitBudget::cli(clock.mono_now(), 1)?,
        &CancelToken::new(),
        clock,
    )?;
    Ok(format!(
        "Checkpoint state auto-saved: {} lanes in flight, {} settled since the chair's save, {} worktrees.{}",
        state.active.len(),
        state.settled.len(),
        state.worktrees.len(),
        if state.unavailable.is_empty() {
            String::new()
        } else {
            let reasons = state
                .unavailable
                .iter()
                .map(|unavailable| {
                    format!(
                        "{}: {}",
                        session::clean(&unavailable.source, 32),
                        session::clean(&unavailable.reason, 120)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(" Unavailable: {reasons}.")
        }
    ))
}
pub(crate) fn with_git<T>(
    host_state: &Path,
    operation: impl FnOnce(
        &UtilityRuntime,
        &SystemExecutor,
        UtilityBudget,
        &CancelToken,
    ) -> Result<T, Error>,
) -> Result<T, Error> {
    let temp = std::fs::canonicalize(std::env::temp_dir())?;
    let anchor = provenant_os::fs::Directory::open_anchor(&temp)?;
    let name = provenant_os::fs::temporary_name()?;
    anchor.mkdir(&name, 0o700)?;
    let result = (|| {
        let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
        let git = std::fs::canonicalize(git)?;
        let runtime = UtilityRuntime::new(git, temp.join(&name), host_state)?;
        let executor = SystemExecutor::new(1)?;
        let budget = UtilityBudget::bounded(Duration::from_secs(1))?;
        operation(&runtime, &executor, budget, &CancelToken::new())
    })();
    let _ = anchor.rmdir(&name);
    result
}
/// The session digest's custody scope, with the layer that set it. The default
/// keeps another project's work out of the chair's context; an unreadable
/// config falls back to it and says so once.
fn digest_scope(roots: &provenant_core::Roots) -> (DigestScope, Option<String>) {
    match provenant_cli::config_reads::show_for(roots, "hook") {
        Ok(read) => match read.knobs.get("session.digest.scope") {
            Some(knob) => {
                let scope = if knob.value.as_str() == Some("all") {
                    DigestScope::All
                } else {
                    DigestScope::Project
                };
                (scope, Some(knob.source.layer.description().to_owned()))
            }
            None => (DigestScope::Project, None),
        },
        Err(error) => {
            warn(
                Warning::new(
                    provenant_records::warning::CONFIG_UNAVAILABLE,
                    format!("session digest: scope setting unavailable ({error}); using project"),
                    provenant_records::warning::detected_source(
                        provenant_records::warning::CONFIG_UNAVAILABLE,
                    ),
                )
                .once_per_change(),
            );
            (DigestScope::Project, None)
        }
    }
}

/// Unreadable config keeps the warn defaults and reports the fallback. The
/// pre-push check is advisory except for the default-branch owner gate and a
/// configured refuse.
fn push_history(roots: &provenant_core::Roots) -> provenant_config::LaneHistory {
    match provenant_cli::config_reads::show_for(roots, "hook") {
        Ok(read) => provenant_config::LaneHistory::from_knobs(&read.knobs),
        Err(error) => {
            warn(
                Warning::new(
                    provenant_records::warning::CONFIG_UNAVAILABLE,
                    format!(
                        "pre-push: policy settings unavailable ({error}); using compiled defaults"
                    ),
                    provenant_records::warning::detected_source(
                        provenant_records::warning::CONFIG_UNAVAILABLE,
                    ),
                )
                .once_per_change(),
            );
            provenant_config::LaneHistory::default()
        }
    }
}

fn pre_push_refuses(
    refusal: &provenant_confinement::push::PushRefusal,
    history: &provenant_config::LaneHistory,
) -> bool {
    use provenant_config::HistoryEffect;
    use provenant_confinement::push::PushRefusal;
    match refusal {
        PushRefusal::DefaultDeletion
        | PushRefusal::LinkedWorktree
        | PushRefusal::NonFastForward { .. } => true,
        PushRefusal::ConflictMarkers { .. } => {
            history.conflict_markers.value == HistoryEffect::Refuse
        }
        PushRefusal::Evidence => false,
    }
}

fn pre_push(remote: &str, globals: &Globals, deadline: Instant) -> Result<(), Error> {
    let bytes = match hook_io::read_stdin(INPUT_CAP, deadline) {
        Ok(bytes) => bytes,
        Err(error) => {
            diagnostic(&format!("pre-push: skipped: unusable hook input: {error}"));
            return Ok(());
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            diagnostic(&format!("pre-push: skipped: unusable hook input: {error}"));
            return Ok(());
        }
    };
    let mut updates = Vec::new();
    for line in text.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if fields.len() != 4
            || fields
                .iter()
                .any(|f| f.len() > 1024 || !f.bytes().all(|b| b.is_ascii_graphic()))
            || !fields[2].starts_with("refs/")
        {
            diagnostic("pre-push: skipped: unrecognised push update");
            return Ok(());
        }
        let (local, remote_oid) = match (GitOid::parse(fields[1]), GitOid::parse(fields[3])) {
            (Ok(local), Ok(remote_oid)) => (local, remote_oid),
            _ => {
                diagnostic("pre-push: skipped: unrecognised object ID in push update");
                return Ok(());
            }
        };
        if std::mem::discriminant(&local) != std::mem::discriminant(&remote_oid) {
            diagnostic("pre-push: skipped: push update uses mixed object formats");
            return Ok(());
        }
        updates.push(PushUpdate {
            local,
            remote_ref: fields[2].into(),
            remote: remote_oid,
        });
    }
    if updates.is_empty() {
        diagnostic("pre-push: skipped: no recognised push updates");
        return Ok(());
    }
    let project = match crate::roots::selected_project(globals.project.as_deref(), true) {
        Ok(project) => project,
        Err(error) => {
            warn(Warning::new(
                provenant_records::warning::PROJECT_UNAVAILABLE,
                format!("pre-push: project unavailable: {error}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::PROJECT_UNAVAILABLE,
                ),
            ));
            return Ok(());
        }
    };
    let resolved = match crate::roots::resolve(
        globals,
        crate::roots::Workspace::At(&project),
        crate::roots::Product::Optional,
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            warn(Warning::new(
                provenant_records::warning::PROJECT_UNAVAILABLE,
                format!("pre-push: project roots unavailable: {error}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::PROJECT_UNAVAILABLE,
                ),
            ));
            return Ok(());
        }
    };
    let history = push_history(&resolved.roots);
    let checked = with_git(
        resolved.roots.state.as_path(),
        |runtime, executor, budget, cancel| {
            let repo = runtime.open_read_repo(executor, &project, budget, cancel)?;
            // The default-branch check contacts the remote and needs a network budget.
            let budget = UtilityBudget::bounded(Duration::from_secs(30))?;
            let result = PushContext {
                repo: &repo,
                runtime,
                executor,
                budget,
                cancel,
                history,
            }
            .check(remote, &updates);
            match result {
                Ok(()) => Ok(()),
                Err(refusal) if pre_push_refuses(&refusal, &history) => {
                    diagnostic(&format!("pre-push: refused: {refusal}"));
                    Err(refusal.into())
                }
                Err(refusal) => {
                    // Missing evidence and an unrecognised push are advisory;
                    // only the default-branch gate and a configured refuse stop
                    // the Git operation.
                    warn(Warning::new(
                        provenant_records::warning::PRE_PUSH_POLICY_ADVISORY,
                        format!("pre-push: {refusal}"),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::PRE_PUSH_POLICY_ADVISORY,
                        ),
                    ));
                    Ok(())
                }
            }
        },
    );
    if let Err(error) = checked {
        let boundary_refusal = error
            .downcast_ref::<provenant_confinement::push::PushRefusal>()
            .is_some_and(|refusal| pre_push_refuses(refusal, &history));
        if boundary_refusal {
            return Err(error);
        }
        warn(Warning::new(
            provenant_records::warning::CHECK_UNAVAILABLE,
            format!("pre-push: check unavailable: {error}"),
            provenant_records::warning::detected_source(
                provenant_records::warning::CHECK_UNAVAILABLE,
            ),
        ));
        return Ok(());
    }
    if let Some(settings) = local_gate_settings(globals, &project)? {
        run_local_gate(&settings, &project)?;
    }
    Ok(())
}

fn local_gate_settings(
    globals: &Globals,
    project: &Path,
) -> Result<Option<provenant_cli::domains::LocalGateSettings>, Error> {
    use provenant_cli::domains::LocalGateMode;
    // Like the lane-history settings, an unreadable host configuration has
    // no known local-gate policy and falls back silently.
    let Ok(resolved) = crate::roots::resolve(
        globals,
        crate::roots::Workspace::At(project),
        crate::roots::Product::Optional,
    ) else {
        return Ok(None);
    };
    let Ok(config) = provenant_cli::config_reads::show_for(&resolved.roots, "hook") else {
        return Ok(None);
    };
    let land = &config.domains.pr.land;
    if land.local_gate.mode != LocalGateMode::Enforce
        && land.local_gate.commands.is_empty()
        && land
            .projects
            .values()
            .all(|project| project.local_gate.is_none())
    {
        return Ok(Some(land.local_gate.clone()));
    }
    let id = match with_git(
        resolved.roots.state.as_path(),
        |runtime, executor, budget, cancel| {
            crate::pr::landing::project_id(
                &resolved.roots,
                runtime,
                executor,
                project,
                budget,
                cancel,
            )
        },
    ) {
        Ok(id) => id,
        Err(_) if land.local_gate.mode == LocalGateMode::Enforce => {
            return Err("local gate settings unavailable".into());
        }
        Err(_) => return Ok(None),
    };
    let enforce = id
        .as_deref()
        .and_then(|id| land.projects.get(id))
        .and_then(|project| project.local_gate.as_ref())
        .and_then(|gate| gate.mode)
        .unwrap_or(land.local_gate.mode)
        == LocalGateMode::Enforce;
    let settings = crate::pr::landing::policy::LandPolicy::resolve(
        land,
        &config.origins,
        id.as_deref(),
        None,
        &Default::default(),
    )
    .and_then(|policy| policy.settings());
    match settings {
        Ok(settings) => Ok(Some(settings.local_gate)),
        Err(_) if enforce => Err("local gate settings unavailable".into()),
        Err(_) => Ok(None),
    }
}

fn run_local_gate(
    settings: &provenant_cli::domains::LocalGateSettings,
    project: &Path,
) -> Result<(), Error> {
    use provenant_cli::domains::LocalGateMode;
    if settings.mode == LocalGateMode::Off || settings.commands.is_empty() {
        return Ok(());
    }
    let executor = match SystemExecutor::new(1) {
        Ok(executor) => executor,
        Err(error) if settings.mode == LocalGateMode::Warn => {
            warn(Warning::new(
                provenant_records::warning::CHECK_UNAVAILABLE,
                format!("pre-push: local gate unavailable: {error}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::CHECK_UNAVAILABLE,
                ),
            ));
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    run_local_gate_with(settings, project, &executor)
}

fn run_local_gate_with(
    settings: &provenant_cli::domains::LocalGateSettings,
    project: &Path,
    executor: &dyn provenant_os::exec::Executor,
) -> Result<(), Error> {
    use provenant_cli::domains::LocalGateMode;
    use provenant_os::exec::{ExecOptions, StreamPolicy, Termination};
    for command in &settings.commands {
        let script = format!("exec 2>&1\n{command}");
        let argv = ["sh".into(), "-c".into(), script.into()];
        let mut options = ExecOptions::new(
            &argv,
            project,
            Duration::from_secs(settings.timeout_seconds),
        );
        options.process_group = true;
        options.cleanup_process_group = true;
        options.stdout = StreamPolicy::Tail { limit: 4096 };
        options.stderr = StreamPolicy::Discard;
        let (failure, output) = match executor.execute(options) {
            Ok(outcome) => {
                let failure = if outcome.timed_out {
                    Some("timed out".to_string())
                } else {
                    match outcome.termination {
                        Termination::Exit(0) => None,
                        Termination::Exit(code) => Some(format!("exit status {code}")),
                        Termination::Signal(signal) => Some(format!("signal {signal}")),
                    }
                };
                (failure, outcome.stdout.bytes)
            }
            Err(error) => (Some(format!("execution failed: {error}")), Vec::new()),
        };
        if let Some(failure) = failure {
            let message = format!(
                "local gate command {:?}: {failure}\n{}",
                provenant_core::bounded_line(command, 200),
                String::from_utf8_lossy(&output)
            );
            if settings.mode == LocalGateMode::Enforce {
                return Err(message.into());
            }
            warn(Warning::new(
                provenant_records::warning::LOCAL_GATE_ADVISORY,
                format!("pre-push: {message}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::LOCAL_GATE_ADVISORY,
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    // The worktree driver includes this module without a unit-test harness.
    #[allow(unused_imports)]
    use super::*;
    #[allow(unused_imports)]
    use serde_json::json;

    #[test]
    fn local_budget_follows_the_configured_timeout() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&state)?;
        }
        std::fs::write(
            state.join("config.toml"),
            "schema_version = 1\n[domains.hooks]\ntimeout_secs = 7\n",
        )?;
        let globals = Globals {
            state_dir: Some(state),
            project: Some(temp.path().to_path_buf()),
            ..Default::default()
        };
        let started = Instant::now();
        let budget = local_budget(&globals, started);
        assert_eq!(budget.timeout_secs, 7);
        assert_eq!(budget.duration, Duration::from_millis(4200));
        assert_eq!(budget.deadline, started + budget.duration);
        assert!(budget.source.contains("config.toml"), "{}", budget.source);
        Ok(())
    }

    #[test]
    fn local_gate_modes_and_checkout() -> Result<(), Error> {
        use provenant_cli::domains::{LocalGateMode, LocalGateSettings};
        let dir = tempfile::tempdir()?;
        let mut settings = LocalGateSettings {
            mode: LocalGateMode::Enforce,
            commands: vec!["test -f marker".into()],
            timeout_seconds: 2,
        };
        std::fs::write(dir.path().join("marker"), "")?;
        run_local_gate(&settings, dir.path())?;
        settings.commands = vec!["exit 17".into()];
        let failure = run_local_gate(&settings, dir.path())
            .unwrap_err()
            .to_string();
        assert!(failure.contains("exit 17") && failure.contains("exit status 17"));
        settings.mode = LocalGateMode::Warn;
        run_local_gate(&settings, dir.path())?;
        settings.mode = LocalGateMode::Off;
        settings.commands = vec!["touch should-not-exist".into()];
        run_local_gate(&settings, dir.path())?;
        assert!(!dir.path().join("should-not-exist").exists());
        settings.mode = LocalGateMode::Enforce;
        settings.commands.clear();
        run_local_gate(&settings, dir.path())?;
        Ok(())
    }

    #[test]
    fn local_gate_failure_reports_output_tail() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let settings = provenant_cli::domains::LocalGateSettings {
            mode: provenant_cli::domains::LocalGateMode::Enforce,
            commands: vec![
                "printf 'gate output pass: fix the code'; printf ' failure tail' >&2; exit 1"
                    .into(),
            ],
            timeout_seconds: 2,
        };
        let diagnostic = run_local_gate(&settings, dir.path())
            .unwrap_err()
            .to_string();
        assert!(diagnostic.contains("gate output pass: fix the code failure tail"));
        Ok(())
    }

    #[test]
    fn local_gate_cleans_up_background_processes() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        use provenant_supervisor::census::{ProcessObservation, SystemProcessObserver};
        assert!(
            std::process::Command::new("mkfifo")
                .arg(dir.path().join("release"))
                .status()?
                .success()
        );
        let settings = provenant_cli::domains::LocalGateSettings {
            mode: provenant_cli::domains::LocalGateMode::Enforce,
            commands: vec!["cat release & echo $! > child.pid".into()],
            timeout_seconds: 2,
        };
        run_local_gate(&settings, dir.path())?;
        let pid: i64 = std::fs::read_to_string(dir.path().join("child.pid"))?
            .trim()
            .parse()?;
        provenant_test_support::wait_for(
            "local gate child termination",
            Duration::from_secs(5),
            || SystemProcessObserver.observe(pid),
            |observation| {
                matches!(observation, ProcessObservation::Absent)
                    || matches!(observation, ProcessObservation::Present(fact) if fact.zombie)
            },
        )?;
        Ok(())
    }

    #[test]
    fn local_gate_timeout_obeys_mode() -> Result<(), Error> {
        use provenant_cli::domains::{LocalGateMode, LocalGateSettings};
        use provenant_os::exec::{ExecError, ExecOptions, ExecOutcome, Executor, Termination};
        struct Timeout;
        impl Executor for Timeout {
            fn execute(&self, _: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                Ok(ExecOutcome {
                    termination: Termination::Signal(9),
                    stdout: Default::default(),
                    stderr: Default::default(),
                    timed_out: true,
                    drain_truncated: false,
                    overflow_stopped: false,
                    cancelled: false,
                    elapsed_micros: 0,
                })
            }
        }
        let mut settings = LocalGateSettings {
            mode: LocalGateMode::Enforce,
            commands: vec!["slow check".into()],
            timeout_seconds: 1,
        };
        let failure = run_local_gate_with(&settings, Path::new("."), &Timeout)
            .unwrap_err()
            .to_string();
        assert!(failure.contains("slow check") && failure.contains("timed out"));
        settings.mode = LocalGateMode::Warn;
        run_local_gate_with(&settings, Path::new("."), &Timeout)?;
        Ok(())
    }

    #[test]
    fn hook_config_read_is_quiet_and_keeps_errors() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        // Product discovery may protect the workspace as its asset root.
        // State must have its own root, independent of that fallback.
        let state_root = tempfile::tempdir()?;
        let state = state_root.path().to_path_buf();
        std::fs::write(
            state.join("config.toml"),
            "schema_version=1\n[domains.routing]\npacing_overrides=[{provider='codex',policy='pace',expires_unix_seconds=9}]\n",
        )?;
        let globals = Globals {
            state_dir: Some(state.clone()),
            ..Default::default()
        };
        let resolved = crate::roots::resolve(
            &globals,
            crate::roots::Workspace::At(temp.path()),
            crate::roots::Product::Optional,
        )?;
        let snapshot = provenant_cli::config_reads::show_for(&resolved.roots, "hook")?;
        assert!(
            snapshot
                .warnings
                .iter()
                .all(|warning| { !warning.message.contains("schedule.expires") })
        );
        std::fs::write(
            state.join("config.toml"),
            "schema_version=1\n[domains.run]\nreview_exempt=false\n",
        )?;
        assert!(provenant_cli::config_reads::show_for(&resolved.roots, "hook").is_err());
        Ok(())
    }

    #[test]
    fn antigravity_hook_payloads_normalise_from_the_declared_event() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let protocol = Some(HookProtocol::NamedGroups {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        let session = "ec33ebf9-0cba-4100-8142-c61503f6c587";
        let lifecycle = json!({
            "conversationId": session,
            "workspacePaths": [temp.path()],
            "transcriptPath": "/tmp/transcript.jsonl"
        });
        let advisory = normalise_advisory_input(
            &serde_json::to_vec(&lifecycle)?,
            Moment::Restart,
            "SessionStart",
            protocol,
        )
        .ok_or("Antigravity SessionStart did not normalize")?;
        assert_eq!(advisory.hook_event_name, "SessionStart");
        assert_eq!(advisory.session_id, session);
        assert_eq!(advisory.cwd, temp.path().to_path_buf());
        assert_eq!(
            advisory.transcript_path.as_deref(),
            Some("/tmp/transcript.jsonl")
        );
        Ok(())
    }

    #[test]
    fn cursor_lifecycle_payload_and_advisory_reply_shapes_are_normalised() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let protocol = Some(HookProtocol::CursorCommands {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        let lifecycle = json!({
            "hook_event_name": "sessionStart",
            "session_id": "cursor-session",
            "conversation_id": "cursor-conversation",
            "workspace_roots": [temp.path()],
            "transcript_path": null
        });
        let advisory = normalise_advisory_input(
            &serde_json::to_vec(&lifecycle)?,
            Moment::Restart,
            "sessionStart",
            protocol,
        )
        .ok_or("Cursor sessionStart did not normalize")?;
        assert_eq!(advisory.hook_event_name, "SessionStart");
        assert_eq!(advisory.session_id, "cursor-session");
        assert_eq!(advisory.cwd, temp.path().to_path_buf());
        assert_eq!(advisory.transcript_path, None);

        let common = br#"{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"checkpoint context"}}"#;
        let cursor =
            provider_advisory_output(common, Moment::Restart, protocol, Some(Harness::Cursor))
                .ok_or("Cursor response did not normalize")?;
        let cursor: serde_json::Value = serde_json::from_slice(&cursor)?;
        assert_eq!(cursor["additional_context"], "checkpoint context");

        let agy_protocol = Some(HookProtocol::NamedGroups {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        let agy =
            provider_advisory_output(common, Moment::Restart, agy_protocol, Some(Harness::Agy))
                .ok_or("Antigravity response did not normalize")?;
        let agy: serde_json::Value = serde_json::from_slice(&agy)?;
        assert_eq!(
            agy["injectSteps"][0]["systemMessage"]["systemMessage"],
            "checkpoint context"
        );
        Ok(())
    }

    #[test]
    fn precompact_guidance_uses_declared_native_context_capability() -> Result<(), Error> {
        let codex_protocol = Some(HookProtocol::CommandGroups {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        let codex = provider_advisory_output(
            b"write the intent section",
            Moment::PreCompact,
            codex_protocol,
            Some(Harness::Codex),
        )
        .ok_or("Codex preCompact response did not normalize")?;
        let codex: serde_json::Value = serde_json::from_slice(&codex)?;
        let codex_message = codex["systemMessage"].as_str().ok_or("Codex notice")?;
        let Some(declaration) = Harness::Codex
            .spec()
            .install
            .map(|install| install.native.precompact_context)
        else {
            return Err("Codex precompact context capability must be declared unsupported".into());
        };
        assert!(!declaration.value);
        let reason = declaration.reason;
        let source = declaration.source;
        assert!(codex_message.contains(reason));
        assert!(codex_message.contains(source));
        assert!(codex.get("additionalContext").is_none());

        let cursor_protocol = Some(HookProtocol::CursorCommands {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        let cursor = provider_advisory_output(
            b"write the intent section",
            Moment::PreCompact,
            cursor_protocol,
            Some(Harness::Cursor),
        )
        .ok_or("Cursor preCompact response did not normalize")?;
        let cursor: serde_json::Value = serde_json::from_slice(&cursor)?;
        let cursor_message = cursor["user_message"].as_str().ok_or("Cursor notice")?;
        let Some(declaration) = Harness::Cursor
            .spec()
            .install
            .map(|install| install.native.precompact_context)
        else {
            return Err("Cursor precompact context capability must be declared unsupported".into());
        };
        assert!(!declaration.value);
        let reason = declaration.reason;
        let source = declaration.source;
        assert!(cursor_message.contains(reason));
        assert!(cursor_message.contains(source));
        assert!(cursor.get("additional_context").is_none());

        let claude_protocol = Some(HookProtocol::CommandGroups {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        let claude = provider_advisory_output(
            b"write the intent section",
            Moment::PreCompact,
            claude_protocol,
            Some(Harness::Claude),
        )
        .ok_or("Claude preCompact response did not normalize")?;
        assert_eq!(claude, b"write the intent section");

        let opencode = provider_advisory_output(
            b"write the intent section",
            Moment::PreCompact,
            Some(HookProtocol::OpenCodePlugin),
            Some(Harness::Opencode),
        )
        .ok_or("OpenCode preCompact response did not normalize")?;
        assert_eq!(opencode, b"write the intent section");
        Ok(())
    }

    #[test]
    fn codex_session_start_accepts_each_declared_native_source() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let protocol = Some(HookProtocol::CommandGroups {
            timeout_unit: provenant_records::HookTimeoutUnit::Seconds,
        });
        for source in ["startup", "resume", "clear", "compact", "fork"] {
            let input = json!({
                "hook_event_name": "SessionStart",
                "session_id": "ec33ebf9-0cba-4100-8142-c61503f6c587",
                "cwd": temp.path(),
                "source": source
            });
            assert!(
                normalise_advisory_input(
                    &serde_json::to_vec(&input)?,
                    Moment::Restart,
                    "SessionStart",
                    protocol,
                )
                .is_some(),
                "documented SessionStart source {source}"
            );
        }
        let unrecognised = json!({
            "hook_event_name": "SessionStart",
            "session_id": "ec33ebf9-0cba-4100-8142-c61503f6c587",
            "cwd": temp.path(),
            "source": "unknown"
        });
        assert!(
            normalise_advisory_input(
                &serde_json::to_vec(&unrecognised)?,
                Moment::Restart,
                "SessionStart",
                protocol,
            )
            .is_none()
        );
        Ok(())
    }
}
