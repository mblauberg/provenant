//! Opt-in chair handoff composition. Hooks read cached quota, never probe it.
use provenant_cli::{Chair, ChairLog, ChairSummary, Globals};
use provenant_core::{Clock, Roots};
use provenant_os::{
    exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination},
    fs::Directory,
    shell::quote_portable,
    sys::hook_io,
};
use provenant_providers::identity::RegisteredAccount;
use provenant_quota::{
    AccountRecord, QuotaSnapshot,
    chair::{SwitchDecision, decide_switch},
};
use provenant_records::{CommandResult, Outcome};
use provenant_workflow::{
    chair::{Handoff, HandoffStore},
    session::{HostSessionId, SessionStore},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type Error = Box<dyn std::error::Error>;
#[derive(Deserialize)]
struct Input {
    hook_event_name: String,
    session_id: HostSessionId,
    cwd: PathBuf,
    transcript_path: Option<PathBuf>,
}
struct Context {
    roots: Roots,
    cwd: PathBuf,
    assets: PathBuf,
    home: PathBuf,
    /// The session's `CLAUDE_CONFIG_DIR`, if the environment names one.
    claude_config: Option<PathBuf>,
    clock: provenant_os::clock::SystemClock,
}
impl Context {
    fn new(globals: &Globals, cwd: &Path) -> Result<Self, Error> {
        terminal_path(cwd)?;
        let cwd = std::fs::canonicalize(cwd)?;
        terminal_path(&cwd)?;
        if !cwd.is_dir() {
            return Err("working directory unavailable".into());
        }
        if let Some(selected) = &globals.project
            && std::fs::canonicalize(selected)? != cwd
        {
            return Err("hook project differs from cwd".into());
        }
        let resolved = crate::roots::resolve(
            globals,
            crate::roots::Workspace::At(&cwd),
            crate::roots::Product::Required,
        )?;
        Ok(Self {
            roots: resolved.roots,
            cwd,
            assets: resolved.assets,
            home: resolved.home,
            claude_config: resolved.claude_config,
            clock: provenant_os::clock::SystemClock::new(),
        })
    }
    fn now(&self) -> i64 {
        self.clock.unix_seconds()
    }
    fn store(&self) -> HandoffStore {
        HandoffStore::new(self.roots.state.clone(), self.cwd.clone())
    }
    fn edge(&self) -> provenant_cli::run::Edge<'_> {
        provenant_cli::run::Edge {
            roots: &self.roots,
            cwd: &self.cwd,
            home: &self.home,
            assets: &self.assets,
        }
    }
}
fn current<'a>(
    accounts: &'a [RegisteredAccount],
    context: &Context,
) -> Result<&'a RegisteredAccount, Error> {
    let dir = context
        .claude_config
        .clone()
        .unwrap_or_else(|| context.home.join(".claude"));
    let dir = std::fs::canonicalize(dir)?;
    let mut matches = accounts.iter().filter(|a| a.directory() == dir);
    let account = matches
        .next()
        .ok_or("current CLAUDE_CONFIG_DIR is not an explicitly registered Claude account")?;
    if matches.next().is_some() {
        return Err("current account registration is ambiguous".into());
    }
    Ok(account)
}
fn cached(roots: &Roots, account: &RegisteredAccount) -> Option<QuotaSnapshot> {
    let key = account.key();
    let adapter = account.adapter();
    if !provenant_quota::component(key) || !provenant_quota::component(adapter) {
        return None;
    }
    let dir = Directory::open_anchor(roots.state.as_path())
        .ok()?
        .open_verified_directory(OsStr::new("quota"))
        .ok()?
        .open_verified_directory(OsStr::new(key))
        .ok()?;
    let name = format!("{adapter}.json");
    let bytes = dir
        .read_bounded(OsStr::new(&name), provenant_quota::MAX_RECORD_BYTES)
        .ok()?;
    let record = AccountRecord::decode(&bytes).ok()?;
    if record.account.adapter != adapter || record.account.account_key != key {
        return None;
    }
    if record.last_error.is_some() {
        return None;
    }
    record.snapshot
}
fn terminal_path(path: &Path) -> Result<&str, Error> {
    path.to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| "launch paths must be UTF-8 without control characters".into())
}
fn fixed_target(context: &Context, target: &RegisteredAccount) -> Result<(), Error> {
    let rotating = context.home.join(".claude");
    let rotating = std::fs::canonicalize(&rotating).unwrap_or(rotating);
    if target.directory() == rotating {
        return Err(
            "~/.claude rotates between accounts; use a fixed ~/.claude-<label> target".into(),
        );
    }
    Ok(())
}
// Hook deadlines must be checked against the real monotonic clock.
#[allow(clippy::disallowed_methods)]
fn check_time(deadline: Option<Instant>) -> Result<(), Error> {
    // The enclosing hook budget already reserves 40% below the installed
    // timeout, so only a short local reserve is needed before starting work.
    if deadline
        .is_some_and(|d| d.saturating_duration_since(Instant::now()) < Duration::from_secs(1))
    {
        return Err("hook deadline near; continuing without a switch".into());
    }
    Ok(())
}
fn hook_timeout_secs(context: &Context) -> u64 {
    provenant_cli::config_reads::show_for(&context.roots, "chair")
        .map(|config| config.domains.hooks.timeout_secs)
        .unwrap_or(provenant_config::DEFAULT_HOOK_TIMEOUT_SECS)
}
fn command(
    context: &Context,
    target: &RegisteredAccount,
    checkpoint: &Path,
) -> Result<String, Error> {
    command_with_executable(
        context,
        target,
        checkpoint,
        &std::env::current_exe()?,
        hook_timeout_secs(context),
    )
}
fn command_with_executable(
    context: &Context,
    target: &RegisteredAccount,
    checkpoint: &Path,
    executable: &Path,
    timeout_secs: u64,
) -> Result<String, Error> {
    // Supply these hooks to the new session even when the target has only its
    // own credentials/settings. No config directory contents are copied.
    fixed_target(context, target)?;
    let checkpoint = terminal_path(checkpoint)?;
    let hook = |leaf: &str| -> Result<String, Error> {
        Ok(format!(
            "{} hook claude {leaf}",
            quote_portable(terminal_path(executable)?)
        ))
    };
    let settings = json!({"hooks":{
        "SessionStart":[{"hooks":[{"type":"command","command":hook("chair-start")?,"timeout":timeout_secs}]}],
        "Stop":[{"hooks":[{"type":"command","command":hook("chair-stop")?,"timeout":timeout_secs}]}],
        "UserPromptSubmit":[{"hooks":[{"type":"command","command":hook("chair-prompt")?,"timeout":timeout_secs}]}]
    }});
    let prompt = format!(
        "Continue the chair handoff from checkpoint {}. Read it and its state/handoff file first. Inspect the listed Fabric lane IDs in the run store before acting; collect existing results and never re-run completed lanes. Preserve the originating authority limits.",
        checkpoint
    );
    let script = format!(
        "cd {} && CLAUDE_CONFIG_DIR={} PROVENANT_STATE_DIR={} claude --settings {} {}",
        quote_portable(terminal_path(&context.cwd)?),
        quote_portable(terminal_path(target.directory())?),
        quote_portable(terminal_path(context.roots.state.as_path())?),
        quote_portable(&settings.to_string()),
        quote_portable(&prompt)
    );
    // Herdr types this into the pane's login shell, which may be fish, so the
    // POSIX script is handed to /bin/sh as one quoted argument.
    Ok(format!("/bin/sh -c {}", quote_portable(&script)))
}
fn execute_herdr(args: &[OsString]) -> Result<Value, Error> {
    let argv = std::iter::once(OsString::from("herdr"))
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();
    let cwd = std::env::current_dir()?;
    let mut options = ExecOptions::new(&argv, &cwd, Duration::from_secs(1));
    options.stdout = StreamPolicy::Capture { limit: 16 * 1024 };
    options.stderr = StreamPolicy::Discard;
    let out = SystemExecutor::new(1)?.execute(options)?;
    if out.termination != Termination::Exit(0) || out.timed_out || out.stdout.truncated {
        return Err("Herdr pane launch unavailable".into());
    }
    Ok(serde_json::from_slice(&out.stdout.bytes)?)
}
fn launch(context: &Context, command: &str, deadline: Option<Instant>) -> Result<String, Error> {
    if std::env::var("HERDR_ENV").as_deref() != Ok("1")
        || std::env::var_os("HERDR_PANE_ID").is_none()
    {
        return Err("not running in a Herdr-managed pane".into());
    }
    check_time(deadline)?;
    let split = execute_herdr(&[
        "pane".into(),
        "split".into(),
        "--current".into(),
        "--direction".into(),
        "right".into(),
        "--cwd".into(),
        context.cwd.as_os_str().to_owned(),
        "--no-focus".into(),
    ])?;
    let pane = split
        .pointer("/result/pane/pane_id")
        .and_then(Value::as_str)
        .ok_or("Herdr did not return the new pane ID")?;
    check_time(deadline)?;
    execute_herdr(&["pane".into(), "run".into(), pane.into(), command.into()])?;
    Ok(pane.into())
}
fn switch(
    context: &Context,
    input: &Input,
    to: Option<&str>,
    dry_run: bool,
    automatic: bool,
    deadline: Option<Instant>,
) -> Result<Option<Value>, Error> {
    let config = provenant_cli::config_reads::read_for(&context.roots, "chair")?;
    let knob = |name: &str| config.knobs.get(name).map(|k| &k.value);
    if automatic && knob("chair.auto_switch").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    check_time(deadline)?;
    if !dry_run && let Some(previous) = context.store().prepared(&input.session_id)? {
        return Ok(Some(prepared_response(context, &previous)));
    }
    let threshold = knob("chair.switch_threshold")
        .and_then(Value::as_u64)
        .unwrap_or(92);
    let allowed = knob("chair.switch_accounts")
        .and_then(Value::as_array)
        .ok_or("invalid switch allow-list")?;
    let accounts = crate::registered_claude(&context.roots)?;
    let current = current(&accounts, context)?;
    let snapshot = cached(&context.roots, current);
    let mut rotating_target = false;
    let targets = allowed
        .iter()
        .filter_map(Value::as_str)
        .filter(|label| *label != current.key() && to.is_none_or(|to| to == *label))
        .filter_map(|label| accounts.iter().find(|a| a.key() == label))
        .filter(|account| {
            let fixed = fixed_target(context, account).is_ok();
            rotating_target |= !fixed;
            fixed
        })
        .collect::<Vec<_>>();
    let snapshots = targets
        .iter()
        .map(|a| cached(&context.roots, a))
        .collect::<Vec<_>>();
    let choices = targets
        .iter()
        .zip(&snapshots)
        .map(|(a, s)| (a.key(), s.as_ref()))
        .collect::<Vec<_>>();
    check_time(deadline)?;
    let decision = decide_switch(
        snapshot.as_ref(),
        &choices,
        threshold,
        context.now(),
        automatic,
        &provenant_cli::quota::quota_freshness(&config.origins, &config.domains.quota),
    );
    let (target, reason) = match decision {
        SwitchDecision::Stay => {
            provenant_records::warning::warn(
                provenant_records::warning::Warning::new(
                    provenant_records::warning::CHAIR_SWITCH_QUOTA_STALE,
                    "chair switch: current quota below threshold or unavailable/stale; continuing",
                    provenant_records::warning::detected_source(
                        provenant_records::warning::CHAIR_SWITCH_QUOTA_STALE,
                    ),
                )
                .once_per_change(),
            );
            return Ok(None);
        }
        SwitchDecision::Switch(label) => (
            targets.iter().find(|a| a.key() == label).copied(),
            "quota-aware chair handoff",
        ),
        SwitchDecision::Refuse(reason) => (
            None,
            if rotating_target {
                "~/.claude rotates between accounts; use a fixed ~/.claude-<label> target"
            } else {
                reason
            },
        ),
    };
    let store = context.store();
    if !dry_run && target.is_none() && store.recorded_refusal(&input.session_id)? {
        return Ok(None);
    }
    let path = store.path(&input.session_id);
    terminal_path(&path)?;
    let mut handoff = Handoff {
        extra: Default::default(),
        session_id: input.session_id.clone(),
        cwd: context.cwd.clone(),
        transcript_path: input.transcript_path.clone(),
        state_handoff_file: None,
        project: None,
        created_unix: context.now(),
        open_lanes: vec![],
        target_account: target.map(|a| a.key().into()),
        reason: reason.into(),
        consumed: false,
    };
    if dry_run {
        return Ok(Some(
            json!({"outcome":if target.is_some() {"prepared"} else {"refused"},"dry_run":true,"target_account":handoff.target_account,"reason":reason,"checkpoint":path,"command":target.map(|a| command(context,a,&path)).transpose()?}),
        ));
    }
    check_time(deadline)?;
    let (project, lanes) =
        provenant_cli::run::chair_snapshot(&context.edge()).map_err(|e| e.message)?;
    check_time(deadline)?;
    handoff.open_lanes = lanes;
    handoff.project = Some(project);
    if SessionStore::new(
        context.roots.state.clone(),
        project,
        input.session_id.clone(),
    )
    .read()?
    .is_some()
    {
        handoff.state_handoff_file = Some(context.roots.state.as_path().join(format!(
            "workflow/projects/{project}/sessions/{}/checkpoint.md",
            input.session_id.as_str()
        )));
    }
    check_time(deadline)?;
    let launch_command = target.map(|a| command(context, a, &path)).transpose()?;
    let (path, fresh) = store.save(&handoff)?;
    if !fresh && let Some(previous) = store.prepared(&input.session_id)? {
        return Ok(Some(prepared_response(context, &previous)));
    }
    let Some(target) = target else {
        if !fresh {
            return Ok(None);
        }
        return Ok(Some(
            json!({"outcome":"refused","reason":reason,"checkpoint":path,"dry_run":false}),
        ));
    };
    check_time(deadline)?;
    let command = launch_command.ok_or("launch command unavailable")?;
    let (pane, launch_error) = if fresh {
        match launch(context, &command, deadline) {
            Ok(pane) => (Some(pane), None),
            Err(error) => {
                check_time(deadline)?;
                (None, Some(error.to_string()))
            }
        }
    } else {
        (
            None,
            Some("handoff already prepared for this session; do not launch again".into()),
        )
    };
    Ok(Some(
        json!({"outcome":"prepared","dry_run":false,"target_account":target.key(),"checkpoint":path,"command":command,"pane":pane,"launch_error":launch_error}),
    ))
}
fn prepared_response(context: &Context, handoff: &Handoff) -> Value {
    let path = context.store().path(&handoff.session_id);
    let recovery = (|| -> Result<String, Error> {
        let label = handoff
            .target_account
            .as_deref()
            .ok_or("handoff target unavailable")?;
        let config = provenant_cli::config_reads::read_for(&context.roots, "chair")?;
        if !config
            .knobs
            .get("chair.switch_accounts")
            .and_then(|k| k.value.as_array())
            .is_some_and(|labels| labels.iter().any(|v| v.as_str() == Some(label)))
        {
            return Err("handoff target is no longer allowed".into());
        }
        let accounts = crate::registered_claude(&context.roots)?;
        let target = accounts
            .iter()
            .find(|a| a.key() == label)
            .ok_or("handoff target is no longer registered")?;
        command(context, target, &path)
    })();
    json!({"outcome":"already_prepared","dry_run":false,"target_account":handoff.target_account,"checkpoint":path,"command":recovery.as_ref().ok(),"launch_error":recovery.as_ref().err().map(|e|e.to_string())})
}
pub fn run(chair: Chair, globals: &Globals) -> u8 {
    let chair = match chair {
        Chair::Log(log) => return log_run(log, globals),
        Chair::Summary(summary) => return summary_run(summary, globals),
        // Dispatched through the control edge before reaching here.
        Chair::Message(_) => unreachable!(),
        chair => chair,
    };
    let Chair::Switch {
        to,
        dry_run,
        session_id,
    } = chair
    else {
        unreachable!()
    };
    let result = (|| -> Result<Value, Error> {
        let cwd = crate::roots::selected_project(globals.project.as_deref(), false)?;
        let context = Context::new(globals, &cwd)?;
        let id = match session_id.or_else(|| {
            std::env::var("CLAUDE_CODE_SESSION_ID")
                .or_else(|_| std::env::var("CLAUDE_SESSION_ID"))
                .ok()
        }) {
            Some(id) => id,
            None if dry_run => "dry-run".into(),
            None => {
                return Err(
                    "a real switch requires --session-id, CLAUDE_CODE_SESSION_ID or CLAUDE_SESSION_ID"
                        .into(),
                );
            }
        };
        let input = Input {
            hook_event_name: "manual".into(),
            session_id: HostSessionId::parse(&id)?,
            cwd: context.cwd.clone(),
            transcript_path: None,
        };
        switch(&context, &input, to.as_deref(), dry_run, false, None)?
            .ok_or_else(|| "no switch decision".into())
    })();
    match result {
        Ok(value) => {
            let refused = value["outcome"] == "refused";
            let human = message(&value);
            let result = CommandResult::new(
                "chair switch",
                if refused {
                    Outcome::Refused
                } else {
                    Outcome::Ok
                },
                value,
            );
            crate::emit(&result, globals, &human, dry_run)
        }
        Err(error) => crate::fail(
            "chair switch",
            Outcome::Refused,
            "CHAIR_SWITCH",
            &error.to_string(),
            provenant_records::command_result::NextStep::condition(
                "resolve the reported switch condition, then rerun `provenant chair switch`",
            ),
            globals,
        ),
    }
}
#[derive(Deserialize, Serialize)]
struct LogInput {
    #[serde(default = "default_log_kind")]
    kind: String,
    markdown: String,
    #[serde(default = "default_log_channel")]
    channel: String,
    #[serde(default)]
    request_ids: Vec<String>,
    #[serde(default)]
    attempt_ids: Vec<String>,
    #[serde(default)]
    issue_ids: Vec<String>,
    #[serde(default)]
    pr_ids: Vec<String>,
    #[serde(default)]
    correction_of: Option<u64>,
}

fn default_log_kind() -> String {
    "markdown".into()
}

fn default_log_channel() -> String {
    "chat".into()
}

fn log_input<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, Error> {
    Ok(serde_json::from_slice(&log_bytes(path)?)?)
}

fn log_request(path: &str) -> Result<(LogInput, Vec<provenant_records::InputWarning>), Error> {
    let bytes = log_bytes(path)?;
    if let Ok(Value::Object(ref map)) = serde_json::from_slice::<Value>(&bytes)
        && map.contains_key("markdown")
    {
        return Ok(provenant_records::decode_input(path, &bytes)?);
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("input is not valid UTF-8: {e}"))?;
    Ok((
        LogInput {
            kind: "markdown".into(),
            markdown: text.to_string(),
            channel: "chat".into(),
            request_ids: Vec::new(),
            attempt_ids: Vec::new(),
            issue_ids: Vec::new(),
            pr_ids: Vec::new(),
            correction_of: None,
        },
        Vec::new(),
    ))
}

#[allow(clippy::disallowed_methods)]
fn log_bytes(path: &str) -> Result<Vec<u8>, Error> {
    const LIMIT: usize = 256 * 1024;
    let bytes = if path == "-" {
        hook_io::read_stdin(LIMIT, Instant::now() + Duration::from_secs(30))?
    } else {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            return Err("input exceeds 256 KiB".into());
        }
        bytes
    };
    Ok(bytes)
}

fn summary_run(command: ChairSummary, globals: &Globals) -> u8 {
    use provenant_workflow::session::{SessionError, SummaryPatch, parse_summary};
    let read_only = !matches!(command, ChairSummary::Update { .. });
    let path = match &command {
        ChairSummary::Show { .. } => "chair summary show",
        ChairSummary::Diff { .. } => "chair summary diff",
        ChairSummary::Update { .. } => "chair summary update",
    };
    let result = (|| -> Result<Value, Error> {
        let resolved = crate::roots::resolve(
            globals,
            crate::roots::Workspace::Project,
            crate::roots::Product::Required,
        )?;
        match command {
            ChairSummary::Show { ref session } | ChairSummary::Diff { ref session, .. } => {
                let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
                let runtime = provenant_confinement::UtilityRuntime::read_only(
                    git,
                    resolved.roots.state.as_path(),
                )?;
                let executor = SystemExecutor::new(1)?;
                let budget = provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?;
                let location = runtime
                    .project_location(
                        &executor,
                        &resolved.project,
                        budget,
                        &provenant_core::CancelToken::new(),
                    )?
                    .location;
                let project = provenant_config::lookup_project(&resolved.roots, &location)?
                    .ok_or("project not registered")?
                    .project_id();
                let store = SessionStore::new(
                    resolved.roots.state.clone(),
                    project,
                    HostSessionId::parse(session)?,
                );
                if let ChairSummary::Diff { from, to, .. } = command {
                    Ok(json!({"diff": store.summary_diff(from, to)?}))
                } else {
                    let checkpoint =
                        store
                            .read()?
                            .ok_or_else(|| SessionError::MissingCheckpoint {
                                session: session.clone(),
                            })?;
                    let summary = parse_summary(&checkpoint.markdown)?;
                    Ok(json!({"summary": summary}))
                }
            }
            ChairSummary::Update {
                session,
                file,
                expect_revision,
                operation_id,
            } => {
                let operation_id = match operation_id {
                    Some(id) => id,
                    None => {
                        let bytes = provenant_os::fs::entropy_128()?;
                        provenant_core::OperationId::parse(&format!(
                            "cli-{}",
                            provenant_core::AttemptId::from_bytes(bytes)
                        ))?
                    }
                };
                let patch: SummaryPatch = log_input(&file)?;
                let context = provenant_cli::fabric::Context::open(
                    resolved.roots,
                    &resolved.home,
                    &resolved.project,
                )?;
                if context.in_lane {
                    return Err("a lane cannot update a chair summary".into());
                }
                let actor = provenant_cli::workflow::session_actor(&context, None)?;
                let keep = provenant_cli::workflow::session_revisions(&context.roots);
                let clock = provenant_os::clock::SystemClock::new();
                let budget = provenant_core::WaitBudget::cli(clock.mono_now(), 5)?;
                let store = SessionStore::new(
                    context.roots.state,
                    context.identity.project,
                    HostSessionId::parse(&session)?,
                )
                .with_chair(context.identity.host, actor)
                .with_revisions(keep);
                store.validate_chair()?;
                let outcome = store.update_summary(
                    patch,
                    expect_revision,
                    &operation_id,
                    budget,
                    &provenant_core::CancelToken::new(),
                    &clock,
                )?;
                Ok(json!({
                    "summary": outcome.summary,
                    "checkpoint": outcome.saved,
                    "operation_id": operation_id,
                    "replayed": outcome.replayed,
                }))
            }
        }
    })();
    match result {
        Ok(value) => {
            let human = serde_json::to_string_pretty(&value).unwrap_or_default();
            crate::emit(
                &CommandResult::new(path, Outcome::Ok, value),
                globals,
                &human,
                read_only,
            )
        }
        Err(error) => {
            if let Some(SessionError::SummaryStale { current_revision }) =
                error.downcast_ref::<SessionError>()
            {
                let mut result = CommandResult::new(
                    path,
                    Outcome::Refused,
                    json!({"current_revision": current_revision}),
                );
                result.error = Some(provenant_records::CommandError::new(
                    "SUMMARY_STALE",
                    error.to_string(),
                    None,
                    vec![provenant_records::command_result::NextStep::condition(
                        "reread with `provenant chair summary show` and reapply the intended change",
                    )],
                ));
                crate::emit(&result, globals, "", false)
            } else if matches!(
                error.downcast_ref::<SessionError>(),
                Some(SessionError::MissingCheckpoint { .. })
            ) {
                crate::fail(
                    path,
                    Outcome::Failed,
                    "MISSING",
                    &error.to_string(),
                    provenant_records::command_result::NextStep::condition(
                        "run `provenant chair summary update` to create the checkpoint, then retry",
                    ),
                    globals,
                )
            } else if matches!(
                error.downcast_ref::<SessionError>(),
                Some(SessionError::DiscoveryIdentity)
            ) {
                // The same code `workflow session` and the handoff use for a
                // session owned by another identity.
                crate::fail(
                    path,
                    Outcome::Refused,
                    "IDENTITY",
                    &error.to_string(),
                    provenant_records::command_result::NextStep::condition(
                        "run the command as the identity that owns this session, then retry",
                    ),
                    globals,
                )
            } else if matches!(
                error.downcast_ref::<SessionError>(),
                Some(
                    SessionError::TooLarge
                        | SessionError::SummaryTooLarge
                        | SessionError::Summary(_)
                )
            ) {
                crate::fail(
                    path,
                    Outcome::Invalid,
                    "INVALID",
                    &error.to_string(),
                    provenant_records::command_result::NextStep::condition(
                        "narrow the summary input and rerun `provenant chair summary update`",
                    ),
                    globals,
                )
            } else {
                crate::fail(
                    path,
                    Outcome::Refused,
                    "CHAIR_SUMMARY",
                    &error.to_string(),
                    provenant_records::command_result::NextStep::condition(
                        "correct the reported condition and rerun `provenant chair summary update`",
                    ),
                    globals,
                )
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("a lane cannot append a chair log")]
struct LaneAppend;

#[allow(clippy::print_stderr)]
fn log_run(command: ChairLog, globals: &Globals) -> u8 {
    use provenant_workflow::log::{Append, LogStore, Retention};
    let read_only = matches!(command, ChairLog::List { .. });
    let path = if read_only {
        "chair log list"
    } else {
        "chair log append"
    };
    let clock = provenant_os::clock::SystemClock::new();
    let result = (|| -> Result<Value, Error> {
        let resolved = crate::roots::resolve(
            globals,
            crate::roots::Workspace::Project,
            crate::roots::Product::Required,
        )?;
        match command {
            ChairLog::Append {
                session,
                file,
                operation_id,
                issued_at,
            } => {
                let created_at = clock.unix_seconds();
                let operation_id = match operation_id {
                    Some(id) => id,
                    None => {
                        let bytes = provenant_os::fs::entropy_128()?;
                        provenant_core::OperationId::parse(&format!(
                            "cli-{}",
                            provenant_core::AttemptId::from_bytes(bytes)
                        ))?
                    }
                };
                let issued_at = issued_at.unwrap_or(created_at);
                let context = provenant_cli::fabric::Context::open(
                    resolved.roots,
                    &resolved.home,
                    &resolved.project,
                )?;
                if context.in_lane {
                    return Err(LaneAppend.into());
                }
                let session_str = match session {
                    Some(s) => s,
                    None => {
                        let host_session = context.host_chair_session().ok_or(
                            "chair log append: no session specified and no host chair session found; provide --session",
                        )?;
                        eprintln!(
                            "provenant: selected chair session {} from {}",
                            host_session.session, host_session.source
                        );
                        host_session.session
                    }
                };
                let file_path = file.as_deref().unwrap_or("-");
                let (input, warnings) = log_request(file_path)?;
                let config = provenant_cli::config_reads::read_for(&context.roots, "chair")?;
                let settings = config.retention;
                let retention = Retention {
                    max_age_seconds: settings.chair_log_days * 86400,
                    replay_horizon_seconds: settings.chair_log_replay_seconds(),
                    max_entries: settings.chair_log_entries,
                    max_bytes: settings.chair_log_bytes,
                };
                let entry = LogStore::new(
                    context.roots.state,
                    context.identity.project,
                    HostSessionId::parse(&session_str)?,
                )
                .append(
                    Append {
                        operation_id,
                        issued_at,
                        host: context.identity.host.to_string(),
                        kind: input.kind,
                        markdown: input.markdown,
                        request_ids: input.request_ids,
                        attempt_ids: input.attempt_ids,
                        issue_ids: input.issue_ids,
                        pr_ids: input.pr_ids,
                        channel: input.channel,
                        correction_of: input.correction_of,
                    },
                    retention,
                    created_at,
                )?;
                let mut data = serde_json::to_value(entry)?;
                if !warnings.is_empty() {
                    data["warnings"] =
                        json!(warnings.iter().map(ToString::to_string).collect::<Vec<_>>());
                }
                Ok(data)
            }
            ChairLog::List {
                session,
                after,
                limit,
            } => {
                let context = provenant_cli::fabric::Context::open_read_only(
                    resolved.roots.clone(),
                    &resolved.home,
                    &resolved.project,
                )?;
                let (session_str, session_source) = match session {
                    Some(s) => (s, "argument --session".to_string()),
                    None => {
                        let host_session = context.host_chair_session().ok_or(
                            "chair log list: no session specified and no host chair session found; provide --session",
                        )?;
                        eprintln!(
                            "provenant: selected chair session {} from {}",
                            host_session.session, host_session.source
                        );
                        (host_session.session, host_session.source)
                    }
                };
                let project = context.identity.project;
                let settings =
                    provenant_cli::config_reads::read_for(&resolved.roots, "chair")?.retention;
                let retention = Retention {
                    max_age_seconds: settings.chair_log_days * 86400,
                    replay_horizon_seconds: settings.chair_log_replay_seconds(),
                    max_entries: settings.chair_log_entries,
                    max_bytes: settings.chair_log_bytes,
                };
                let page = LogStore::new(
                    resolved.roots.state,
                    project,
                    HostSessionId::parse(&session_str)?,
                )
                .page(after, limit as usize, retention, clock.unix_seconds())?;
                let mut data = serde_json::to_value(page)?;
                data["session"] = json!(session_str);
                data["session_source"] = json!(session_source);
                Ok(data)
            }
        }
    })();
    match result {
        Ok(value) => {
            let human = serde_json::to_string_pretty(&value).unwrap_or_default();
            crate::emit(
                &CommandResult::new(path, Outcome::Ok, value),
                globals,
                &human,
                read_only,
            )
        }
        Err(error) => {
            let code = if error.is::<LaneAppend>() {
                "IN_LANE"
            } else {
                match error.downcast_ref::<provenant_workflow::log::Error>() {
                    Some(provenant_workflow::log::Error::Expired) => "CHAIR_LOG_EXPIRED",
                    Some(provenant_workflow::log::Error::Future) => "CHAIR_LOG_FUTURE",
                    _ => "CHAIR_LOG",
                }
            };
            crate::fail(
                path,
                Outcome::Refused,
                code,
                &error.to_string(),
                provenant_records::command_result::NextStep::condition(
                    "correct the reported log condition, then rerun the chair log command",
                ),
                globals,
            )
        }
    }
}

fn message(value: &Value) -> String {
    if value["dry_run"] == true && value["target_account"].is_string() {
        return format!(
            "Dry run: target {}. Planned checkpoint: {}.\n{}",
            value["target_account"].as_str().unwrap_or("unknown"),
            value["checkpoint"].as_str().unwrap_or("unavailable"),
            value["command"].as_str().unwrap_or("")
        );
    }
    if value["outcome"] == "already_prepared" {
        let recovery = value["command"].as_str().map(|command| format!("If no successor session is running, use this exact recovery command:\n{command}"))
            .unwrap_or_else(|| format!("Recovery command unavailable: {}", value["launch_error"].as_str().unwrap_or("check the handoff target registration")));
        return format!(
            "Chair handoff already prepared. Inspect the successor before launching again. Checkpoint: {}. {recovery}",
            value["checkpoint"].as_str().unwrap_or("unavailable")
        );
    }
    if value["outcome"] == "refused" {
        return format!(
            "Chair switch refused: {}. Checkpoint log: {}",
            value["reason"].as_str().unwrap_or("unavailable"),
            value["checkpoint"].as_str().unwrap_or("unavailable")
        );
    }
    format!(
        "Chair handoff: target {}. Checkpoint: {}. Stop this session after the handoff. {}\n{}",
        value["target_account"].as_str().unwrap_or("unknown"),
        value["checkpoint"].as_str().unwrap_or("unavailable"),
        value["pane"]
            .as_str()
            .map(|p| format!(
                "Opened pane {p}; launch admission is not proof of session readiness."
            ))
            .unwrap_or_else(|| format!(
                "{}; run this exact command:",
                value["launch_error"].as_str().unwrap_or("dry run")
            )),
        value["command"].as_str().unwrap_or("")
    )
}
/// The session's Claude config directory relative to home, so a report can find
/// its transcript even when no registered account owns the directory.
fn config_hint(context: &Context) -> Option<String> {
    let dir = context
        .claude_config
        .clone()
        .unwrap_or_else(|| context.home.join(".claude"));
    let relative = std::fs::canonicalize(dir)
        .ok()?
        .strip_prefix(std::fs::canonicalize(&context.home).ok()?)
        .ok()?
        .to_owned();
    let text = relative.to_str()?;
    (!text.is_empty()
        && text.len() <= 64
        && relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_))))
    .then(|| text.to_owned())
}
// Identity is resolved through the provider adapter on every session start.
// The config directory selects auth state and never supplies account identity.
#[allow(clippy::print_stderr)] // Attribution warns the operator; it never blocks the hook.
fn session_identity(context: &Context) -> provenant_telemetry::usage::AccountIdentity {
    use provenant_telemetry::usage::AccountIdentity;

    let identity = (|| -> Result<_, provenant_providers::ProviderError> {
        let live = provenant_providers::quota_live::LiveQuota::new(
            &context.roots,
            &context.home,
            &provenant_providers::accounts::Settings::default(),
        )
        .map_err(|_| provenant_providers::ProviderError::UnknownIdentity)?;
        // The chair state carries the Claude configuration directory, so the
        // identity comes from that harness's adapter, named by registry data.
        let claude = provenant_records::Harness::Claude.spec().identity.name;
        let adapter = provenant_providers::REGISTRY
            .iter()
            .find(|registration| registration.adapter.id() == claude)
            .ok_or(provenant_providers::ProviderError::UnknownIdentity)?;
        let directory = context
            .claude_config
            .clone()
            .unwrap_or_else(|| context.home.join(".claude"));
        adapter.adapter.session_identity(&live, &directory)
    })();
    identity.unwrap_or_else(|_| {
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::ACCOUNT_IDENTITY_UNVERIFIED,
                "Claude account identity could not be verified; usage is attributed as unknown",
                provenant_records::warning::detected_source(
                    provenant_records::warning::ACCOUNT_IDENTITY_UNVERIFIED,
                ),
            )
            .once_per_change(),
        );
        AccountIdentity::unknown()
    })
}

// Attribution is best effort and must not prevent consuming a handoff.
fn record_start(context: &Context, input: &Input) {
    let project = if crate::usage::attribution_enabled(&context.roots) {
        crate::hooks::with_git(
            context.roots.state.as_path(),
            |runtime, executor, budget, cancel| {
                let location = runtime
                    .project_location(executor, &context.cwd, budget, cancel)?
                    .location;
                Ok(provenant_config::lookup_project(&context.roots, &location)?
                    .map(|binding| binding.project_id()))
            },
        )
        .ok()
        .flatten()
    } else {
        None
    };
    provenant_telemetry::usage::record_chair(
        &context.roots,
        &provenant_os::clock::SystemClock::new(),
        session_identity(context),
        input.session_id.as_str(),
        project,
        config_hint(context).as_deref(),
    );
}
// The hook protocol imposes real wall-time input and execution caps.
// The hook's switch outcome is reported on stderr for the caller that keys on its exit code.
#[allow(clippy::disallowed_methods)]
pub fn hook(start: bool, globals: &Globals, deadline: Instant) -> u8 {
    let result = (|| -> Result<Option<Value>, Error> {
        let input_deadline = deadline.min(Instant::now() + Duration::from_secs(1));
        let input = hook_io::read_stdin(1024 * 1024, input_deadline)?;
        // A native subagent arrives with its own task prompt. Return before any
        // handoff is consumed or chair attribution recorded: neither belongs to
        // the subagent's session, and neither may appear in its context.
        if crate::hooks::hook_marks_subagent(&input) {
            return Ok(None);
        }
        let input: Input = serde_json::from_slice(&input)?;
        if input.hook_event_name
            != if start {
                "SessionStart"
            } else {
                "UserPromptSubmit"
            }
            || !input.cwd.is_absolute()
        {
            return Err("invalid chair hook input".into());
        }
        check_time(Some(deadline))?;
        let context = Context::new(globals, &input.cwd)?;
        check_time(Some(deadline))?;
        if start {
            // Consume any handoff first, so attribution never spends its deadline.
            let handoff = if context.store().pending(context.now())?.is_some() {
                let accounts = crate::registered_claude(&context.roots)?;
                let target = current(&accounts, &context)?;
                check_time(Some(deadline))?;
                context
                    .store()
                    .consume(target.key(), &input.session_id, context.now())?
            } else {
                None
            };
            record_start(&context, &input);
            let Some(handoff) = handoff else {
                return Ok(None);
            };
            let path = context.store().path(&handoff.session_id);
            let mut text = format!(
                "Chair account-switch checkpoint consumed. Source session: {}. Read checkpoint {} and its state/handoff file before acting. The checkpoint lists open Fabric lanes by ID. Inspect these IDs in the run store and collect their results; never re-run completed lanes. Preserve originating authority limits.",
                handoff.session_id.as_str(),
                path.display()
            );
            // The source session's standing grants, goal and owner asks carry
            // over; save them into this session's checkpoint before relying
            // on its own hooks.
            if let Ok(now) = context.clock.wall_now()
                && let Some(standing) = handoff.standing(&context.roots.state, now)
            {
                text.push_str("\n\n");
                text.push_str(&standing);
            }
            Ok(Some(
                json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":text}}),
            ))
        } else {
            let Some(value) = switch(&context, &input, None, false, true, Some(deadline))? else {
                return Ok(None);
            };
            let text = message(&value);
            if value["outcome"] != "prepared" {
                Ok(Some(json!({"continue":true,"systemMessage":text})))
            } else {
                Ok(Some(
                    json!({"continue":false,"stopReason":text,"systemMessage":text}),
                ))
            }
        }
    })();
    match result {
        Ok(Some(value)) => {
            let _ = hook_io::write_stdout(format!("{value}\n").as_bytes(), deadline);
        }
        Ok(None) => {}
        Err(error) => {
            let _ = writeln!(
                io::stderr().lock(),
                "chair switch unavailable: {}",
                error.to_string().chars().take(512).collect::<String>()
            );
        }
    }
    0
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    // The hook timing test measures real monotonic time.
    #[test]
    fn chair_log_request_warns_with_the_source_file_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.json");
        std::fs::write(
            &path,
            br#"{"kind":"update","markdown":"kept","channel":"chat","future":true}"#,
        )
        .unwrap();
        let (input, warnings) = super::log_request(path.to_str().unwrap()).unwrap();
        assert_eq!(input.markdown, "kept");
        assert_eq!(warnings[0].source, path.to_str().unwrap());
        assert_eq!(warnings[0].key, "future");
    }

    #[test]
    fn chair_command_and_hook_run_the_same_in_every_shell() -> Result<(), super::Error> {
        use super::*;
        use provenant_core::{PathResolver, RootInputs};
        use std::os::unix::fs::PermissionsExt;
        struct Resolver;
        impl PathResolver for Resolver {
            fn resolve_existing_ancestor(&self, path: &Path) -> io::Result<PathBuf> {
                Ok(path.into())
            }
        }
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().canonicalize()?;
        let cwd = home.join(r"a b/$x's\y");
        std::fs::create_dir_all(&cwd)?;
        let context = Context {
            roots: RootInputs::new(home.clone(), cwd.clone()).resolve(&Resolver)?,
            cwd: cwd.clone(),
            assets: home.join("assets"),
            home: home.clone(),
            claude_config: None,
            clock: provenant_os::clock::SystemClock::new(),
        };
        let target = RegisteredAccount::new("claude", "work", home.join(".claude-work"))?;
        let checkpoint = home.join("checkpoint.md");
        // The hook command carries this executable path, so it needs the same quoting.
        let executable = home.join(r"e'x\ec/provenant");
        std::fs::create_dir_all(executable.parent().ok_or("executable directory")?)?;
        std::fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\"\n")?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        // A fake claude prints its working directory, config and state variables, and argv.
        let bin = home.join("bin");
        std::fs::create_dir(&bin)?;
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$CLAUDE_CONFIG_DIR\" \"$PROVENANT_STATE_DIR\" \"$@\"\n",
        )?;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700))?;
        let command = command_with_executable(
            &context,
            &target,
            &checkpoint,
            &executable,
            provenant_config::DEFAULT_HOOK_TIMEOUT_SECS,
        )?;
        let env = vec![(
            OsString::from("PATH"),
            OsString::from(format!("{}:/usr/bin:/bin", bin.display())),
        )];
        // Each shell stands in for the user's login shell, which parses the pane
        // command, and the hook command, which Claude runs through a shell.
        for shell in ["/bin/sh", "/bin/bash", "/bin/zsh"] {
            if shell != "/bin/sh" && !Path::new(shell).is_file() {
                continue;
            }
            let argv = if shell == "/bin/zsh" {
                vec![
                    shell.into(),
                    "-f".into(),
                    "-c".into(),
                    command.clone().into(),
                ]
            } else {
                vec![shell.into(), "-c".into(), command.clone().into()]
            };
            let mut options = ExecOptions::new(&argv, &home, Duration::from_secs(2));
            options.env = Some(env.as_slice());
            options.stdout = StreamPolicy::Capture { limit: 16 * 1024 };
            let output = SystemExecutor::new(1)?.execute(options)?;
            assert_eq!(
                output.termination,
                Termination::Exit(0),
                "shell={shell} outcome={output:?}"
            );
            let output = std::str::from_utf8(&output.stdout.bytes)?;
            let mut lines = output.lines();
            assert_eq!(lines.next(), cwd.to_str());
            assert_eq!(lines.next(), target.directory().to_str());
            assert_eq!(lines.next(), context.roots.state.as_path().to_str());
            assert_eq!(lines.next(), Some("--settings"));
            let settings: Value = serde_json::from_str(lines.next().ok_or("missing settings")?)?;
            let hook = settings["hooks"]["SessionStart"][0]["hooks"][0]["command"]
                .as_str()
                .ok_or("missing hook command")?;
            assert_eq!(
                hook,
                format!(
                    "{} hook claude chair-start",
                    super::quote_portable(executable.to_str().ok_or("executable")?)
                )
            );
            assert_eq!(
                settings["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(),
                Some(
                    format!(
                        "{} hook claude chair-stop",
                        super::quote_portable(executable.to_str().ok_or("executable")?)
                    )
                    .as_str()
                )
            );
            let hook_argv = if shell == "/bin/zsh" {
                vec![shell.into(), "-f".into(), "-c".into(), hook.into()]
            } else {
                vec![shell.into(), "-c".into(), hook.into()]
            };
            let mut hook_options = ExecOptions::new(&hook_argv, &home, Duration::from_secs(2));
            hook_options.stdout = StreamPolicy::Capture { limit: 16 * 1024 };
            let hook_output = SystemExecutor::new(1)?.execute(hook_options)?;
            assert_eq!(hook_output.termination, Termination::Exit(0));
            assert_eq!(
                std::str::from_utf8(&hook_output.stdout.bytes)?,
                format!("{}\nhook\nclaude\nchair-start\n", executable.display())
            );
            assert!(
                lines
                    .next()
                    .is_some_and(|prompt| prompt.contains("checkpoint.md"))
            );
        }
        assert!(
            command_with_executable(
                &context,
                &target,
                &checkpoint,
                Path::new("/a\nb/provenant"),
                provenant_config::DEFAULT_HOOK_TIMEOUT_SECS,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn chair_quote_encodes_apostrophes_and_backslashes() {
        assert_eq!(super::quote_portable("/a b/$x"), "'/a b/$x'");
        assert_eq!(super::quote_portable("/a'b"), "'/a'\"'\"'b'");
        assert_eq!(super::quote_portable("'a''"), "\"'\"'a'\"'\"\"'\"");
        assert_eq!(super::quote_portable(r"/a\b"), r#"'/a'"\\"'b'"#);
        assert_eq!(super::quote_portable(r"\"), r#""\\""#);
        assert_eq!(super::quote_portable(""), "''");
    }

    #[test]
    fn chair_launch_paths_require_utf8() {
        use super::*;
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
        assert!(terminal_path(&path).is_err());
    }
    #[test]
    fn chair_log_request_table_test_markdown_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (
                "# Title\n- item 1\n- item 2",
                "markdown",
                "# Title\n- item 1\n- item 2",
                "chat",
            ),
            (
                "Just simple markdown line",
                "markdown",
                "Just simple markdown line",
                "chat",
            ),
            (
                r#"{"kind":"update","markdown":"hello world","channel":"cli"}"#,
                "update",
                "hello world",
                "cli",
            ),
            (
                r#"{"markdown":"only markdown field"}"#,
                "markdown",
                "only markdown field",
                "chat",
            ),
            (
                r#"{"other":"no markdown field"}"#,
                "markdown",
                r#"{"other":"no markdown field"}"#,
                "chat",
            ),
        ];

        for (content, expected_kind, expected_md, expected_channel) in cases {
            let path = dir.path().join("input.txt");
            std::fs::write(&path, content).unwrap();
            let (input, warnings) = super::log_request(path.to_str().unwrap()).unwrap();
            assert_eq!(input.kind, expected_kind, "content: {content}");
            assert_eq!(input.markdown, expected_md, "content: {content}");
            assert_eq!(input.channel, expected_channel, "content: {content}");
            assert!(warnings.is_empty());
        }
    }

    #[test]
    fn chair_log_append_and_list_roundtrip_markdown_and_json() {
        use provenant_core::{OperationId, ProjectId, RootInputs, StateRoot};
        use provenant_workflow::log::{Append, LogStore, Retention};
        use provenant_workflow::session::HostSessionId;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        provenant_os::fixture::private_state_dir(&state).unwrap();
        let mut inputs = RootInputs::new(tmp.path().join("home"), tmp.path().join("checkout"));
        inputs.state_dir = Some(state);
        let root = StateRoot::resolve(&inputs, &provenant_os::fs::SystemPathResolver).unwrap();
        let project = ProjectId::from_bytes([1; 16]);
        let session = HostSessionId::parse("test-sess").unwrap();
        let store = LogStore::new(root, project, session);
        let retention = Retention {
            max_age_seconds: 86400,
            replay_horizon_seconds: 3600,
            max_entries: 100,
            max_bytes: 1024 * 1024,
        };
        let cases = [
            (
                "raw markdown append",
                "markdown",
                "raw markdown append",
                "chat",
            ),
            (
                r#"{"kind":"progress","markdown":"json progress update","channel":"custom"}"#,
                "progress",
                "json progress update",
                "custom",
            ),
        ];
        for (i, (raw, exp_kind, exp_md, exp_channel)) in cases.iter().enumerate() {
            let file = tmp.path().join(format!("entry-{i}.txt"));
            std::fs::write(&file, raw).unwrap();
            let (input, _) = super::log_request(file.to_str().unwrap()).unwrap();
            assert_eq!(input.kind, *exp_kind);
            assert_eq!(input.markdown, *exp_md);
            assert_eq!(input.channel, *exp_channel);
            store
                .append(
                    Append {
                        operation_id: OperationId::parse(&format!("op-{i}")).unwrap(),
                        issued_at: i as i64 + 1,
                        host: "localhost".into(),
                        kind: input.kind,
                        markdown: input.markdown,
                        request_ids: input.request_ids,
                        attempt_ids: input.attempt_ids,
                        issue_ids: input.issue_ids,
                        pr_ids: input.pr_ids,
                        channel: input.channel,
                        correction_of: input.correction_of,
                    },
                    retention,
                    i as i64 + 1,
                )
                .unwrap();
        }
        let page = store.page(None, 50, retention, 100).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].update.markdown, "raw markdown append");
        assert_eq!(page.entries[0].update.kind, "markdown");
        assert_eq!(page.entries[1].update.markdown, "json progress update");
        assert_eq!(page.entries[1].update.kind, "progress");
    }

    #[test]
    fn chair_hook_timeout_comes_from_the_hooks_domain() -> Result<(), super::Error> {
        use super::*;
        use provenant_core::RootInputs;
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().canonicalize()?;
        let mut inputs = RootInputs::new(home.clone(), home.clone());
        inputs.state_dir = Some(home.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(roots.state.as_path())?;
        }
        let context = Context {
            roots,
            cwd: home.clone(),
            assets: home.clone(),
            home,
            claude_config: None,
            clock: provenant_os::clock::SystemClock::new(),
        };
        assert_eq!(hook_timeout_secs(&context), 10);
        std::fs::write(
            context.roots.state.as_path().join("config.toml"),
            "schema_version = 1\n[domains.hooks]\ntimeout_secs = 7\n",
        )?;
        assert_eq!(hook_timeout_secs(&context), 7);
        Ok(())
    }

    #[test]
    fn chair_hook_reserves_time_before_snapshot_and_launch() {
        use super::*;
        let instant = Instant::now();
        assert!(check_time(None).is_ok());
        assert!(check_time(Some(instant + Duration::from_secs(8))).is_ok());
        assert!(check_time(Some(instant + Duration::from_millis(900))).is_err());
        assert!(check_time(Some(instant)).is_err());
    }
}
