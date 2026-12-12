//! Gate evidence: validation, command execution and pull-request CI waiting.
use super::{LandingError, model::*, ports::Forge};
use crate::pr::observer::{Clock, WallClock};
use crate::pr::status::{CiCheck, CiCompletion, Required, ci_completion};
use provenant_cli::domains::{GateKind, PrCiMode, PrCiSettings};
use std::time::{Duration, Instant};

/// Reports independently of forge reads and stops promptly when the wait ends.
pub(super) struct ProgressReporter {
    stop: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
    state: std::sync::Arc<std::sync::Mutex<String>>,
}
impl ProgressReporter {
    #[allow(
        clippy::disallowed_methods,
        reason = "progress output writes to stderr at the gate boundary"
    )]
    pub(super) fn new(subject: String, interval: Duration) -> Self {
        Self::with_sink(
            subject,
            interval,
            Box::new(|line| {
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "{line}");
            }),
        )
    }

    #[allow(clippy::disallowed_methods, reason = "wall-clock progress boundary")]
    fn with_sink(subject: String, interval: Duration, sink: Box<dyn Fn(String) + Send>) -> Self {
        let started = Instant::now();
        sink(format!("land: waiting on {subject}, state pending"));
        let (stop, receiver) = std::sync::mpsc::channel();
        let state = std::sync::Arc::new(std::sync::Mutex::new("pending".to_owned()));
        let worker_state = std::sync::Arc::clone(&state);
        let interval = interval.max(Duration::from_millis(1));
        let worker = std::thread::spawn(move || {
            while matches!(
                receiver.recv_timeout(interval),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                let state = worker_state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                sink(format!(
                    "land: waiting on {subject} for {}s, state {state}",
                    started.elapsed().as_secs()
                ));
            }
        });
        Self {
            stop,
            worker: Some(worker),
            state,
        }
    }

    pub(super) fn set_state(&self, state: &GateResult) {
        *self.state.lock().unwrap_or_else(|error| error.into_inner()) = format!("{state:?}");
    }
}
impl Drop for ProgressReporter {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn failed(message: impl Into<String>) -> LandingError {
    LandingError::Failed(message.into())
}

fn check_issues(definition: &GateDefinition, evidence: &GateEvidence) -> Vec<(String, GateResult)> {
    let names = if definition.kind == GateKind::Commands {
        &definition.commands
    } else {
        &definition.checks
    };
    names
        .iter()
        .filter_map(|name| {
            let named: Vec<_> = evidence
                .checks
                .iter()
                .filter(|check| check.name == *name)
                .collect();
            let matching: Vec<_> = named
                .iter()
                .filter(|check| {
                    definition.kind == GateKind::Commands
                        || definition
                            .issuer
                            .as_ref()
                            .is_none_or(|issuer| check.issuer.as_ref() == Some(issuer))
                })
                .collect();
            if matching.is_empty() {
                return Some((
                    format!(
                        "{name}: {}",
                        if named.is_empty() {
                            "missing"
                        } else {
                            "wrong issuer"
                        }
                    ),
                    GateResult::Missing,
                ));
            }
            let issues: Vec<_> = matching
                .iter()
                .filter(|check| check.result != GateResult::Passed)
                .collect();
            if issues.is_empty() {
                None
            } else {
                let result = if issues.iter().any(|check| {
                    matches!(
                        check.result,
                        GateResult::Missing | GateResult::Skipped | GateResult::Neutral
                    )
                }) {
                    GateResult::Missing
                } else if issues
                    .iter()
                    .any(|check| check.result == GateResult::Failed)
                {
                    GateResult::Failed
                } else {
                    GateResult::Pending
                };
                Some((
                    format!(
                        "{name}: {}",
                        issues
                            .iter()
                            .map(|check| format!("{:?}", check.result).to_lowercase())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    result,
                ))
            }
        })
        .collect()
}

fn evaluate_checks(
    definition: &GateDefinition,
    issues: &[(String, GateResult)],
) -> Result<GateResult, LandingError> {
    if definition.checks.is_empty() {
        return Err(failed("unmet gate: no required checks are configured"));
    }
    if issues
        .iter()
        .any(|(_, state)| *state == GateResult::Missing)
    {
        return Err(failed(format!(
            "unmet gate: {}",
            issues
                .iter()
                .map(|(message, _)| message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    Ok(
        if issues.iter().any(|(_, state)| *state == GateResult::Failed) {
            GateResult::Failed
        } else if !issues.is_empty() {
            GateResult::Pending
        } else {
            GateResult::Passed
        },
    )
}

fn evaluate_commands(
    definition: &GateDefinition,
    evidence: &GateEvidence,
) -> Result<GateResult, LandingError> {
    if definition.commands.is_empty() {
        return Err(failed("unmet gate: no gate commands are configured"));
    }
    if let Some(executor) = &definition.executor
        && evidence.issuer.as_ref() != Some(executor)
    {
        return Err(failed(format!(
            "unmet gate: evidence was not produced by executor {executor}"
        )));
    }
    for item in &definition.coverage {
        if !evidence.coverage.contains(item) {
            return Err(failed(format!(
                "unmet gate: coverage {item} is missing from the evidence"
            )));
        }
    }
    match evidence.result {
        GateResult::Passed | GateResult::Failed | GateResult::Pending => {
            Ok(evidence.result.clone())
        }
        GateResult::Missing | GateResult::Skipped | GateResult::Neutral => Err(failed(
            format!("unmet gate: command plan result is {:?}", evidence.result).to_lowercase(),
        )),
    }
}

/// Evaluate provenance, binding and check diagnostics once for the driver.
/// Evidence already on record for the candidate's tree: a member head whose
/// tree is the candidate's and whose required checks passed. The evidence is
/// rebound to the candidate and names the head it came from.
pub fn reusable_evidence(
    forge: &mut dyn super::ports::Forge,
    candidate: &Candidate,
    definition: &GateDefinition,
) -> Option<GateEvidence> {
    if definition.kind != GateKind::Checks {
        return None;
    }
    for step in &candidate.steps {
        let head = &step.pr.head;
        let Some(mut observed) = forge
            .checks(head)
            .ok()
            .and_then(|runs| runs.into_iter().next())
        else {
            continue;
        };
        if observed.commit != *head || observed.tree != candidate.tree {
            continue;
        }
        observed.commit = candidate.commit.clone();
        let Ok(mut evidence) = super::adapters::bind_evidence(candidate, definition, &observed)
        else {
            continue;
        };
        if evidence.result != GateResult::Passed {
            continue;
        }
        evidence.reused_from_commit = Some(head.clone());
        return Some(evidence);
    }
    None
}

pub fn assess_evidence(
    candidate: &Candidate,
    definition: &GateDefinition,
    evidence: &GateEvidence,
) -> (Result<GateResult, LandingError>, String) {
    let issues = check_issues(definition, evidence);
    let names = if definition.kind == GateKind::Commands {
        &definition.commands
    } else {
        &definition.checks
    };
    let wrong_tree = evidence.commit != candidate.commit || evidence.tree != candidate.tree;
    let unmet = if wrong_tree {
        names
            .iter()
            .map(|name| format!("{name}: evidence is for another commit or tree"))
            .collect::<Vec<_>>()
            .join("; ")
    } else {
        issues
            .iter()
            .map(|(message, _)| message.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    };
    let result = if wrong_tree {
        Err(failed(format!(
            "gate evidence is bound to commit {} tree {}, not candidate {} tree {}",
            evidence.commit, evidence.tree, candidate.commit, candidate.tree
        )))
    } else if evidence.definition_digest != definition.digest {
        Err(failed(
            "gate evidence was produced for a different gate definition",
        ))
    } else {
        match definition.kind {
            GateKind::Checks => evaluate_checks(definition, &issues),
            GateKind::Commands => evaluate_commands(definition, evidence),
        }
    };
    (result, unmet)
}

/// Execute a configured command plan in an isolated candidate checkout.
#[allow(
    clippy::disallowed_methods,
    reason = "gate command execution owns its wall-clock timeout, git boundary and stderr output"
)]
pub fn execute_commands(
    project: &std::path::Path,
    state: &std::path::Path,
    candidate: &Candidate,
    definition: &GateDefinition,
) -> Result<GateEvidence, LandingError> {
    execute_commands_with_observer(
        project,
        state,
        candidate,
        definition,
        &provenant_supervisor::census::SystemProcessObserver,
    )
}

#[allow(
    clippy::disallowed_methods,
    reason = "gate command execution owns its wall-clock timeout, git boundary and stderr output"
)]
fn execute_commands_with_observer(
    project: &std::path::Path,
    state: &std::path::Path,
    candidate: &Candidate,
    definition: &GateDefinition,
    process_observer: &'static (dyn provenant_supervisor::census::ProcessObserver + Send + Sync),
) -> Result<GateEvidence, LandingError> {
    if definition.commands.is_empty() {
        return Err(failed("unmet gate: no gate commands are configured"));
    }
    if definition
        .executor
        .as_deref()
        .is_some_and(|executor| executor != "local")
    {
        return Err(failed(
            "unsupported command gate executor; only local is available",
        ));
    }
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_secs(definition.timeout_seconds);
    let ports = provenant_config::PortTable::read_for(Some(project), state)
        .map_err(|error| failed(format!("cannot resolve worktree layout port: {error}")))?;
    let checkout =
        crate::verify::DetachedCheckout::new(project, &ports, &candidate.commit, "land-gate")
            .map_err(|error| failed(format!("cannot create gate checkout: {error}")))?;
    let common =
        provenant_os::git::repository_path(project, provenant_os::git::RepositoryPath::CommonDir)
            .map_err(|error| failed(format!("cannot resolve gate repository: {error}")))?;
    let env = std::env::vars_os()
        .filter(|(key, _)| {
            key != "PROVENANT_BUILD_LOCAL_ROOT"
                && !["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"]
                    .iter()
                    .any(|name| {
                        key == name
                            && !definition
                                .env_passthrough
                                .iter()
                                .any(|allowed| allowed == name)
                    })
        })
        .chain(std::iter::once((
            "PROVENANT_BUILD_LOCAL_ROOT".into(),
            checkout.path.as_os_str().to_owned(),
        )))
        .collect();
    use provenant_run::build::{
        self, Job, JobKind, Origin, Output, Priority, SnapshotSource, Step,
    };
    if deadline <= std::time::Instant::now() {
        return Err(failed(format!(
            "gate command timed out after {}s: {}",
            definition.timeout_seconds, definition.commands[0]
        )));
    }
    let job = Job {
        id: format!(
            "gate-{}-{}",
            std::process::id(),
            provenant_os::clock::now_unix_millis()
        ),
        project_key: provenant_config::project_key_for(project)
            .unwrap_or_else(|| provenant_config::project_key(&common)),
        project: project.to_path_buf(),
        origin: Origin::Landing,
        owner: format!("landing-{}", std::process::id()),
        kind: JobKind::Gate {
            name: "commands".into(),
        },
        priority: Priority::Train,
        source: SnapshotSource::Commit {
            repo_common_dir: common,
            commit: candidate.commit.clone(),
        },
        verify_base: None,
        steps: definition
            .commands
            .iter()
            .map(|command| Step {
                cwd_rel: Default::default(),
                argv: vec!["sh".into(), "-c".into(), command.into()],
            })
            .collect(),
        stop_on_failure: true,
        env,
        output: Output::Capture {
            limit_bytes: 8 * 1024 * 1024,
        },
        timeout: Some(deadline.saturating_duration_since(std::time::Instant::now())),
        sandboxed: false,
        prelude: None,
    };
    let context = build::RunContext {
        state: state.to_path_buf(),
        home: std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| project.to_path_buf()),
        strategy: build::strategy(&ports.build).value,
        cancel: provenant_core::CancelToken::new(),
        process_observer,
    };
    // The gate deadline includes admission, not just the spawned commands.
    let (finished, wait) = std::sync::mpsc::channel::<()>();
    let cancel = context.cancel.clone();
    let watchdog = std::thread::spawn(move || {
        if wait
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .is_err()
        {
            cancel.cancel();
        }
    });
    let execution = build::run(job, &context);
    let _ = finished.send(());
    let _ = watchdog.join();
    let expired = context.cancel.is_cancelled();
    if expired && execution.is_err() {
        return Err(failed(format!(
            "gate command timed out after {}s: {}",
            definition.timeout_seconds, definition.commands[0]
        )));
    }
    let execution =
        execution.map_err(|error| failed(format!("cannot execute gate command: {error}")))?;
    if let Some(capture) = &execution.captured {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&capture.stdout);
        let _ = std::io::stderr().write_all(&capture.stderr);
    }
    if execution.outcome.timed_out || expired {
        let index = execution.step_exits.len().saturating_sub(1);
        let command = &definition.commands[index.min(definition.commands.len() - 1)];
        return Err(failed(format!(
            "gate command timed out after {}s: {command}",
            definition.timeout_seconds
        )));
    }
    let mut checks = Vec::new();
    let mut result = GateResult::Passed;
    for (command, exit) in definition.commands.iter().zip(&execution.step_exits) {
        let passed = exit.is_some_and(|exit| exit.code == Some(0));
        let verdict = if passed {
            GateResult::Passed
        } else {
            GateResult::Failed
        };
        checks.push(CheckEvidence {
            name: command.clone(),
            issuer: None,
            app_id: None,
            result: verdict,
        });
        if !passed {
            result = GateResult::Failed;
            break;
        }
    }
    let executor = "local".to_owned();
    for check in &mut checks {
        check.issuer = Some(executor.clone());
    }
    Ok(GateEvidence {
        commit: candidate.commit.clone(),
        tree: candidate.tree.clone(),
        definition_digest: definition.digest.clone(),
        checks,
        issuer: Some(executor),
        coverage: definition.coverage.clone(),
        result,
        pool: definition.pool.clone(),
        duration_seconds: Some(started.elapsed().as_secs()),
        reused_from_commit: None,
        extra: Default::default(),
    })
}

/// Whether a pull request's own CI run is still outstanding under `policy`.
fn ci_outstanding(
    forge: &mut dyn Forge,
    pr: &EligiblePr,
    policy: &PrCiSettings,
    required_names: &[String],
    timeout: Duration,
) -> Result<bool, LandingError> {
    let wait = match policy.mode {
        PrCiMode::None => return Ok(false),
        PrCiMode::OptIn => {
            let label = policy.label.as_deref().unwrap_or_default();
            !label.is_empty() && forge.labels(pr.number)?.iter().any(|have| have == label)
        }
        PrCiMode::Always | PrCiMode::Affected => true,
    };
    if !wait {
        return Ok(false);
    }
    let reading = forge.observe_head(pr, required_names, timeout)?;
    if let Some(error) = reading.quota_error() {
        return Err(LandingError::RateLimited(error.into_payload().message));
    }
    if policy.mode == PrCiMode::Affected
        && reading.observed.is_empty()
        && reading.required_policy.is_empty()
    {
        return Ok(false);
    }
    Ok(!reading.complete)
}

/// Require the saved check policy to pass on the PR's current head itself.
/// Queue landing uses this after candidate checks and again for each member
/// immediately before its match-head merge.
pub(super) fn require_delivery_queue_ci(
    forge: &mut dyn Forge,
    pr: &EligiblePr,
) -> Result<(), LandingError> {
    let reading = forge.observe_head(pr, &[], Duration::from_secs(60))?;
    if let Some(error) = reading.quota_error() {
        return Err(LandingError::RateLimited(error.into_payload().message));
    }
    if reading
        .pr_head
        .is_some_and(|head| head.to_string() != pr.head)
    {
        return Err(LandingError::PullRequestChanged(pr.number));
    }
    if reading.pr_head.is_none()
        || !reading.fresh_at(WallClock.now(), crate::pr::observer::HEAD_MAX_AGE)
    {
        return Err(LandingError::Pending(format!(
            "pull request head moved or CI observation is stale for {}",
            pr.head
        )));
    }
    if !reading.complete {
        return Err(LandingError::Pending(format!(
            "required CI is absent, stale or inconclusive on current pull request head {}",
            pr.head
        )));
    }
    let checks: Vec<_> = reading
        .observed
        .iter()
        .map(|check| CiCheck {
            head: check.head.clone(),
            name: check.name.clone(),
            bucket: check.bucket.clone(),
            app: check.app,
        })
        .collect();
    let required: Vec<_> = reading
        .required_policy
        .iter()
        .map(|check| Required {
            name: check.name.clone(),
            app: check.app,
        })
        .collect();
    match ci_completion(
        "OPEN",
        &pr.head,
        &checks,
        &required,
        forge.review_gate_contexts(),
    ) {
        CiCompletion::Green => Ok(()),
        CiCompletion::Failed => Err(LandingError::UnmetGate(format!(
            "required CI failed on current pull request head {}",
            pr.head
        ))),
        CiCompletion::Pending | CiCompletion::Unavailable => Err(LandingError::Pending(format!(
            "required CI is absent, stale or inconclusive on current pull request head {}",
            pr.head
        ))),
    }
}

/// Follow the configured pull-request CI evidence policy without bypassing forge requirements.
///
/// Waiting never alters what the forge requires: required checks remain enforced
/// by the forge and by the candidate gate, so skipping an optional wait loses nothing.
/// The wait ends at `patience_seconds`, the configured gate bound, as
/// [`LandingError::Pending`]: the landing owner records the member as pending
/// and a later submission resumes it. A rate-limited read waits for its reset
/// only when it fits inside that bound.
pub fn await_pr_ci(
    forge: &mut dyn Forge,
    prs: &[EligiblePr],
    policy: &PrCiSettings,
    required_names: &[String],
    poll_seconds: u64,
    patience_seconds: u64,
    progress_interval: Duration,
) -> Result<(), LandingError> {
    #[allow(clippy::disallowed_methods, reason = "polling boundary")]
    await_pr_ci_with(
        forge,
        prs,
        policy,
        required_names,
        (poll_seconds, patience_seconds),
        &std::thread::sleep,
        &|number| ProgressReporter::new(format!("pull request #{number} CI"), progress_interval),
    )
}

fn await_pr_ci_with(
    forge: &mut dyn Forge,
    prs: &[EligiblePr],
    policy: &PrCiSettings,
    _required_names: &[String],
    (poll_seconds, patience_seconds): (u64, u64),
    pause: &dyn Fn(Duration),
    progress: &dyn Fn(u64) -> ProgressReporter,
) -> Result<(), LandingError> {
    let poll = Duration::from_secs(poll_seconds);
    let patience = Duration::from_secs(patience_seconds);
    for pr in prs {
        if policy.mode == PrCiMode::None {
            break;
        }
        let _progress = progress(pr.number);
        let mut waited = Duration::ZERO;
        loop {
            let remaining = patience.saturating_sub(waited);
            if remaining.is_zero() {
                return Err(LandingError::Pending(format!(
                    "warning: pull request #{} CI is still running after {}s; resubmit to resume",
                    pr.number,
                    waited.as_secs()
                )));
            }
            let before = WallClock.now();
            let outstanding = ci_outstanding(forge, pr, policy, _required_names, remaining)?;
            let elapsed =
                Duration::try_from(WallClock.now().duration_since(before)).unwrap_or_default();
            waited = waited.saturating_add(elapsed);
            if !outstanding {
                break;
            }
            let remaining = patience.saturating_sub(waited);
            if remaining.is_zero() {
                return Err(LandingError::Pending(format!(
                    "warning: pull request #{} CI is still running after {}s; resubmit to resume",
                    pr.number,
                    waited.as_secs()
                )));
            }
            let interval = forge.observation_interval().unwrap_or(poll);
            let slice = interval.min(remaining);
            pause(slice);
            waited = waited.saturating_add(slice);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::landing::fakes::FakeForge;
    use crate::pr::landing::ports::{Mergeability, PullRequestInfo, PullRequestState};
    use crate::pr::landing::test_support::LandingFixture;
    use std::cell::Cell;

    const HEAD: &str = "1111111111111111111111111111111111111111";

    struct GateCensusObserver {
        child_pid_file: std::sync::Mutex<Option<std::path::PathBuf>>,
        censused_child_pid: std::sync::Mutex<Option<i64>>,
    }

    impl provenant_supervisor::census::ProcessObserver for GateCensusObserver {
        fn boot_identity(&self) -> Result<String, provenant_supervisor::census::CensusError> {
            provenant_supervisor::census::SystemProcessObserver.boot_identity()
        }

        fn observe(&self, pid: i64) -> provenant_supervisor::census::ProcessObservation {
            provenant_supervisor::census::SystemProcessObserver.observe(pid)
        }

        fn census(
            &self,
            max_entries: usize,
        ) -> Result<provenant_supervisor::census::Census, provenant_supervisor::census::CensusError>
        {
            use provenant_supervisor::census::ProcessObservation;
            let pid_file = self
                .child_pid_file
                .lock()
                .map_err(|_| provenant_supervisor::census::CensusError::InvalidRecord)?
                .clone();
            let child_pid = match pid_file {
                Some(path) => {
                    let bytes = match std::fs::read_to_string(path) {
                        Ok(bytes) => bytes,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                        Err(error) => {
                            return Err(provenant_supervisor::census::CensusError::ProcessList(
                                error,
                            ));
                        }
                    };
                    if bytes.is_empty() {
                        None
                    } else {
                        Some(bytes.trim().parse().map_err(|_| {
                            provenant_supervisor::census::CensusError::InvalidRecord
                        })?)
                    }
                }
                None => None,
            };
            *self
                .censused_child_pid
                .lock()
                .map_err(|_| provenant_supervisor::census::CensusError::InvalidRecord)? = child_pid;
            let observation = child_pid.map_or(ProcessObservation::Absent, |pid| {
                provenant_supervisor::census::SystemProcessObserver.observe(pid)
            });
            let (facts, unknown, absent) = match observation {
                ProcessObservation::Present(fact) => (vec![fact], vec![], vec![]),
                ProcessObservation::Unknown(issue) => (
                    vec![],
                    child_pid.into_iter().map(|pid| (pid, issue)).collect(),
                    vec![],
                ),
                ProcessObservation::Absent => (vec![], vec![], child_pid.into_iter().collect()),
            };
            // The test names the one background PID it starts, so this
            // controlled census is complete for its cleanup assertion.
            provenant_supervisor::census::Census::from_observations(
                facts,
                unknown,
                absent,
                true,
                false,
                max_entries,
            )
        }
    }

    static GATE_CENSUS_OBSERVER: GateCensusObserver = GateCensusObserver {
        child_pid_file: std::sync::Mutex::new(None),
        censused_child_pid: std::sync::Mutex::new(None),
    };

    fn gate_census_child(pid_file: Option<&std::path::Path>) {
        if let Ok(mut current) = GATE_CENSUS_OBSERVER.child_pid_file.lock() {
            *current = pid_file.map(std::path::Path::to_path_buf);
        }
        if let Ok(mut censused) = GATE_CENSUS_OBSERVER.censused_child_pid.lock() {
            *censused = None;
        }
    }

    #[test]
    fn gate_background_child_stays_alive_until_cleanup() {
        let (Ok(pid_file), Ok(ready_addr)) = (
            std::env::var("PROVENANT_GATE_CHILD_PID_FILE"),
            std::env::var("PROVENANT_GATE_CHILD_READY_ADDR"),
        ) else {
            return;
        };
        std::fs::write(&pid_file, std::process::id().to_string()).unwrap();
        let mut stream = std::net::TcpStream::connect(ready_addr).unwrap();
        use std::io::{Read, Write};
        writeln!(stream, "{}", std::process::id()).unwrap();
        let mut byte = [0];
        let _ = stream.read(&mut byte);
    }

    fn await_gate_background_child(
        listener: std::net::TcpListener,
    ) -> std::sync::mpsc::Receiver<std::net::TcpStream> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = ready_tx.send(stream);
            }
        });
        ready_rx
    }

    fn open_info(number: u64, head: &str) -> PullRequestInfo {
        PullRequestInfo {
            number,
            head: head.into(),
            base_branch: "main".into(),
            author: "author".into(),
            state: PullRequestState::Open,
            mergeability: Mergeability::Unknown,
            merged_commit: None,
            stack: None,
            draft: false,
        }
    }

    fn validate_evidence(
        candidate: &Candidate,
        definition: &GateDefinition,
        evidence: &GateEvidence,
    ) -> Result<GateResult, LandingError> {
        assess_evidence(candidate, definition, evidence).0
    }
    fn candidate(steps: usize) -> Candidate {
        LandingFixture::candidate_with_steps(steps)
    }
    fn definition() -> GateDefinition {
        LandingFixture::definition()
    }
    fn evidence(result: GateResult, issuer: Option<&str>) -> GateEvidence {
        LandingFixture::evidence("c", result, issuer)
    }
    fn pr(number: u64, head: &str) -> EligiblePr {
        LandingFixture::pr(number, head)
    }
    #[test]
    fn gate_check_results_follow_the_declared_result_states() {
        let cases = [
            (Some(GateResult::Passed), Some(GateResult::Passed)),
            (Some(GateResult::Failed), Some(GateResult::Failed)),
            (Some(GateResult::Pending), Some(GateResult::Pending)),
            (Some(GateResult::Skipped), None),
            (Some(GateResult::Neutral), None),
            (Some(GateResult::Missing), None),
            (None, None),
        ];
        for (observed, expected) in cases {
            let mut evidence =
                LandingFixture::evidence("c", observed.clone().unwrap_or(GateResult::Passed), None);
            if observed.is_none() {
                evidence.checks.clear();
            }
            let result = validate_evidence(
                &LandingFixture::candidate_with_steps(1),
                &LandingFixture::definition(),
                &evidence,
            );
            match expected {
                Some(expected) => assert_eq!(result.unwrap(), expected),
                None => assert!(matches!(result, Err(LandingError::Failed(_)))),
            }
        }
    }
    #[test]
    fn unexpected_issuer_does_not_satisfy_a_pinned_gate() {
        let mut pinned = LandingFixture::definition();
        pinned.issuer = Some("15368".into());
        let wrong = LandingFixture::evidence("c", GateResult::Passed, Some("1"));
        assert!(validate_evidence(&candidate(1), &pinned, &wrong).is_err());
        let right = LandingFixture::evidence("c", GateResult::Passed, Some("15368"));
        assert_eq!(
            validate_evidence(&candidate(1), &pinned, &right).unwrap(),
            GateResult::Passed
        );
    }
    #[test]
    fn evidence_for_another_commit_tree_or_definition_is_rejected() {
        let mut other = LandingFixture::evidence("c", GateResult::Passed, None);
        other.commit = "x".into();
        assert!(validate_evidence(&candidate(1), &definition(), &other).is_err());
        let mut other = LandingFixture::evidence("c", GateResult::Passed, None);
        other.tree = "x".into();
        assert!(validate_evidence(&candidate(1), &definition(), &other).is_err());
        let mut other = LandingFixture::evidence("c", GateResult::Passed, None);
        other.definition_digest = "x".into();
        assert!(validate_evidence(&candidate(1), &definition(), &other).is_err());
    }
    #[test]
    fn command_gate_reports_the_failed_command() {
        let mut def = LandingFixture::definition();
        def.kind = GateKind::Commands;
        def.commands = vec!["cargo test --example fixture".into()];
        let mut red = LandingFixture::evidence("c", GateResult::Failed, None);
        red.result = GateResult::Failed;
        red.checks[0].name = def.commands[0].clone();
        let (result, unmet) = assess_evidence(&candidate(1), &def, &red);
        assert_eq!(result.unwrap(), GateResult::Failed);
        assert!(unmet.contains(&def.commands[0]));
    }

    #[test]
    fn command_gate_checks_executor_coverage_and_result() {
        let mut def = definition();
        def.kind = GateKind::Commands;
        def.commands = vec!["true".into()];
        def.executor = Some("pool".into());
        def.coverage = vec!["unit".into()];
        let mut good = evidence(GateResult::Passed, None);
        good.issuer = Some("pool".into());
        good.coverage = vec!["unit".into()];
        assert_eq!(
            validate_evidence(&candidate(1), &def, &good).unwrap(),
            GateResult::Passed
        );
        let mut wrong = good.clone();
        wrong.issuer = Some("other".into());
        assert!(validate_evidence(&candidate(1), &def, &wrong).is_err());
        let mut uncovered = good.clone();
        uncovered.coverage.clear();
        assert!(validate_evidence(&candidate(1), &def, &uncovered).is_err());
        let mut red = good.clone();
        red.result = GateResult::Failed;
        assert_eq!(
            validate_evidence(&candidate(1), &def, &red).unwrap(),
            GateResult::Failed
        );
        let mut skipped = good;
        skipped.result = GateResult::Skipped;
        assert!(validate_evidence(&candidate(1), &def, &skipped).is_err());
    }
    fn pending_forge() -> FakeForge {
        let mut forge = FakeForge::default();
        forge.pull_requests.insert(1, open_info(1, HEAD));
        // The pending run belongs to the pull request's own head, the commit
        // the shared observer binds checks to.
        let mut pending = evidence(GateResult::Pending, None);
        pending.commit = HEAD.into();
        forge.check_runs.insert(HEAD.into(), vec![pending]);
        forge
    }
    #[test]
    fn required_review_gate_does_not_hold_landing_ci_pending() {
        use crate::pr::landing::fakes::RequiredCiCheck;

        let mut forge = FakeForge::default();
        forge.pull_requests.insert(1, open_info(1, HEAD));
        forge.required_ci_policies.insert(
            "main".into(),
            Some(vec![RequiredCiCheck {
                name: "verdict".into(),
                app_id: None,
            }]),
        );
        forge.review_gate_contexts = vec!["verdict".into()];
        let mut build = evidence(GateResult::Passed, None);
        build.commit = HEAD.into();
        build.checks[0].name = "build".into();
        let mut verdict = evidence(GateResult::Pending, None);
        verdict.commit = HEAD.into();
        verdict.checks[0].name = "verdict".into();
        forge.check_runs.insert(HEAD.into(), vec![build, verdict]);

        let result = require_delivery_queue_ci(&mut forge, &pr(1, HEAD));

        assert!(result.is_ok(), "a review gate listed as required is not CI");
    }

    #[test]
    fn queue_ci_requires_the_pinned_app_and_a_passing_required_check() {
        use crate::pr::landing::fakes::RequiredCiCheck;

        for (app, result, expected_green) in [
            (Some(15368), GateResult::Passed, true),
            (Some(15368), GateResult::Skipped, false),
            (Some(2), GateResult::Passed, false),
        ] {
            let mut forge = FakeForge::default();
            forge.pull_requests.insert(1, open_info(1, HEAD));
            forge.required_ci_policies.insert(
                "main".into(),
                Some(vec![RequiredCiCheck {
                    name: "build".into(),
                    app_id: Some(15368),
                }]),
            );
            let mut build = evidence(result, None);
            build.commit = HEAD.into();
            build.checks[0].name = "build".into();
            build.checks[0].app_id = app;
            forge.check_runs.insert(HEAD.into(), vec![build]);

            let outcome = require_delivery_queue_ci(&mut forge, &pr(1, HEAD));
            if expected_green {
                assert!(outcome.is_ok());
            } else {
                assert!(matches!(outcome, Err(LandingError::Pending(_))));
            }
        }
    }
    // Spec: docs/specs/cli.md#landing-adds-no-merge-authority
    #[test]
    fn pending_pr_ci_reports_repeatedly_while_waiting() {
        let (tx, rx) = std::sync::mpsc::channel();
        let progress = |number| {
            ProgressReporter::with_sink(
                format!("pull request #{number} CI"),
                Duration::from_millis(1),
                Box::new({
                    let tx = tx.clone();
                    move |line| {
                        tx.send(line).unwrap();
                    }
                }),
            )
        };
        let mut forge = pending_forge();
        let first = Cell::new(true);
        let result = await_pr_ci_with(
            &mut forge,
            &[pr(1, HEAD)],
            &PrCiSettings {
                mode: PrCiMode::Always,
                label: None,
            },
            &[],
            (1, 2),
            &|_| {
                if first.replace(false) {
                    rx.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                rx.recv_timeout(Duration::from_secs(2)).unwrap();
            },
            &progress,
        );
        assert!(matches!(result, Err(LandingError::Pending(_))));
    }
    fn waits(mode: PrCiMode, label: Option<&str>, labelled: bool, runs: bool) -> u32 {
        let mut forge = pending_forge();
        if !runs {
            forge.check_runs.clear();
        }
        if labelled {
            forge.labels.insert(1, vec!["full-ci".into()]);
        }
        let policy = PrCiSettings {
            mode,
            label: label.map(str::to_owned),
        };
        let slept = Cell::new(0u32);
        // The run never resolves, so the wait ends only at the limit.
        let result = await_pr_ci_with(
            &mut forge,
            &[pr(1, HEAD)],
            &policy,
            &[],
            (3600, 7200),
            &|_| slept.set(slept.get() + 1),
            &|number| ProgressReporter::new(format!("PR #{number}"), Duration::from_secs(60)),
        );
        if slept.get() > 0 {
            // An unfinished run is pending at the bound, never a failure.
            assert!(matches!(result, Err(LandingError::Pending(_))));
        } else {
            assert!(result.is_ok());
        }
        slept.get()
    }
    #[test]
    fn pr_ci_modes_decide_whether_to_wait() {
        assert!(waits(PrCiMode::Always, None, false, true) > 0);
        assert!(waits(PrCiMode::Always, None, false, false) > 0);
        assert_eq!(waits(PrCiMode::None, None, false, true), 0);
        assert_eq!(waits(PrCiMode::OptIn, Some("full-ci"), false, true), 0);
        assert!(waits(PrCiMode::OptIn, Some("full-ci"), true, true) > 0);
        assert!(waits(PrCiMode::Affected, None, false, true) > 0);
        assert_eq!(waits(PrCiMode::Affected, None, false, false), 0);
    }

    #[test]
    fn pr_ci_wait_uses_adapter_cadence_and_bounds_it_by_patience() {
        let settings = provenant_cli::wait::Settings {
            pr_interval_ms: 37,
            ..Default::default()
        };
        let fast = Duration::from_millis(settings.pr_interval_ms);
        let mut forge = pending_forge();
        forge.next_observation_interval = Some(fast);
        let pauses = std::cell::RefCell::new(Vec::new());
        let result = await_pr_ci_with(
            &mut forge,
            &[pr(1, HEAD)],
            &PrCiSettings {
                mode: PrCiMode::Always,
                label: None,
            },
            &[],
            (3, 1),
            &|pause| pauses.borrow_mut().push(pause),
            &|number| ProgressReporter::new(format!("PR #{number}"), Duration::from_secs(60)),
        );
        assert!(matches!(result, Err(LandingError::Pending(_))));
        let pauses = pauses.borrow();
        assert!(pauses.iter().all(|pause| *pause <= fast));
        assert!(pauses.iter().copied().sum::<Duration>() <= Duration::from_secs(1));
    }

    #[test]
    fn configured_check_that_has_not_reported_keeps_land_waiting() {
        let mut forge = FakeForge::default();
        forge.pull_requests.insert(1, open_info(1, HEAD));
        let mut passing_other_check = evidence(GateResult::Passed, None);
        passing_other_check.commit = HEAD.into();
        passing_other_check.checks[0].name = "optional".into();
        forge
            .check_runs
            .insert(HEAD.into(), vec![passing_other_check]);
        let policy = PrCiSettings {
            mode: PrCiMode::Always,
            label: None,
        };
        let required = vec!["ci-status".to_owned()];
        let slept = Cell::new(0_u32);
        let result = await_pr_ci_with(
            &mut forge,
            &[pr(1, HEAD)],
            &policy,
            &required,
            (3600, 7200),
            &|_| slept.set(slept.get() + 1),
            &|number| ProgressReporter::new(format!("PR #{number}"), Duration::from_secs(60)),
        );
        assert!(matches!(result, Err(LandingError::Pending(_))));
        assert!(slept.get() > 0);
    }

    #[test]
    #[cfg(unix)]
    #[allow(
        clippy::disallowed_methods,
        reason = "exercise command process isolation"
    )]
    fn command_scrubs_credentials_and_cleans_background_on_success() {
        use std::process::Command;
        const MARKER: &str = "PROVENANT_GATE_HYGIENE_CHILD";
        if std::env::var_os(MARKER).is_none() {
            let child_home = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "pr::landing::gate::tests::command_scrubs_credentials_and_cleans_background_on_success", "--nocapture"])
                .env("HOME", child_home.path())
                .env(
                    "PROVENANT_GIT",
                    provenant_os::git::resolve_git_executable(None).unwrap(),
                )
                .env("PROVENANT_ADMISSION_SLOTS", "1")
                .env(MARKER, "1").env("GH_TOKEN", "gate-test").env("GITHUB_TOKEN", "gate-test").env("GH_ENTERPRISE_TOKEN", "gate-test").output().unwrap();
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "child did not run the hygiene test"
            );
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let repository = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = provenant_os::fixture::git_command()
                .arg("-C")
                .arg(repository.path())
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        std::fs::write(repository.path().join("f"), "x").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "fixture"]);
        let provenance_config = repository.path().join(".provenant");
        std::fs::create_dir_all(&provenance_config).unwrap();
        std::fs::write(
            provenance_config.join("config.toml"),
            "[build]\nstrategy = \"slots\"\noffload = \"auto\"\n\n[admission.build]\nslots = 1\nwait_seconds = 30\n",
        )
        .unwrap();
        let mut cand = candidate(1);
        cand.commit = git(&["rev-parse", "HEAD"]);
        cand.tree = git(&["rev-parse", "HEAD^{tree}"]);
        let mut def = definition();
        def.kind = GateKind::Commands;
        def.executor = Some("local".into());
        def.commands = vec!["test -z \"$GH_TOKEN$GITHUB_TOKEN$GH_ENTERPRISE_TOKEN\"".into()];
        gate_census_child(None);
        assert_eq!(
            execute_commands_with_observer(
                repository.path(),
                repository.path(),
                &cand,
                &def,
                &GATE_CENSUS_OBSERVER,
            )
            .unwrap()
            .result,
            GateResult::Passed
        );
        def.env_passthrough = vec!["GH_TOKEN".into()];
        def.commands = vec![
            "test \"$GH_TOKEN\" = gate-test && test -z \"$GITHUB_TOKEN$GH_ENTERPRISE_TOKEN\""
                .into(),
        ];
        assert_eq!(
            execute_commands_with_observer(
                repository.path(),
                repository.path(),
                &cand,
                &def,
                &GATE_CENSUS_OBSERVER,
            )
            .unwrap()
            .result,
            GateResult::Passed
        );
        def.env_passthrough.clear();
        let dir = tempfile::tempdir().unwrap();
        for (suffix, expected_success) in [("0", true), ("1", false)] {
            let child_pid_path = dir.path().join(format!("child-pid-{suffix}"));
            let release_path = dir.path().join(format!("release-{suffix}"));
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let ready_addr = listener.local_addr().unwrap();
            gate_census_child(Some(&child_pid_path));
            let ready = await_gate_background_child(listener);
            let child_test =
                "pr::landing::gate::tests::gate_background_child_stays_alive_until_cleanup";
            let command = format!(
                "PROVENANT_GATE_CHILD_PID_FILE='{}' PROVENANT_GATE_CHILD_READY_ADDR='{}' '{}' --exact '{}' --nocapture & while [ ! -s '{}' ]; do :; done; while [ ! -e '{}' ]; do :; done; test -z \"$GH_TOKEN$GITHUB_TOKEN$GH_ENTERPRISE_TOKEN\"; exit {suffix}",
                child_pid_path.display(),
                ready_addr,
                std::env::current_exe().unwrap().display(),
                child_test,
                child_pid_path.display(),
                release_path.display(),
            );
            def.commands = vec![command];
            let project = repository.path().to_path_buf();
            let state = project.clone();
            let candidate = cand.clone();
            let definition = def.clone();
            let execution = std::thread::spawn(move || {
                execute_commands_with_observer(
                    &project,
                    &state,
                    &candidate,
                    &definition,
                    &GATE_CENSUS_OBSERVER,
                )
            });
            let child_stream = ready
                .recv_timeout(Duration::from_secs(30))
                .expect("background child did not signal readiness");
            let mut child_pid_line = String::new();
            use std::io::BufRead as _;
            std::io::BufReader::new(child_stream.try_clone().unwrap())
                .read_line(&mut child_pid_line)
                .unwrap();
            let child_pid = child_pid_line.trim().parse::<i64>().unwrap();
            std::fs::write(&release_path, b"").unwrap();
            let result = execution.join().unwrap().unwrap();
            assert_eq!(result.result == GateResult::Passed, expected_success);
            assert_eq!(
                *GATE_CENSUS_OBSERVER.censused_child_pid.lock().unwrap(),
                Some(child_pid),
                "the complete controlled census must include the named child"
            );
            assert!(
                matches!(
                    provenant_supervisor::census::SystemProcessObserver.observe(child_pid),
                    provenant_supervisor::census::ProcessObservation::Absent
                ),
                "background process outlived command completion"
            );
            drop(child_stream);
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test builds a scratch repository"
    )]
    fn commands_run_in_an_isolated_checkout_and_clean_up() {
        let dir = std::env::temp_dir().join(format!("gate-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = provenant_os::fixture::git_command()
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("f"), "x").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "c"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        let mut cand = candidate(1);
        cand.commit = commit;
        cand.tree = tree;
        let mut def = definition();
        def.kind = GateKind::Commands;
        def.commands = vec!["test -f f".into()];
        def.executor = Some("local".into());
        let got = execute_commands(&dir, &dir, &cand, &def).unwrap();
        assert_eq!(got.result, GateResult::Passed);
        assert_eq!(got.issuer.as_deref(), Some("local"));
        assert_eq!(got.commit, cand.commit);
        assert_eq!(got.tree, cand.tree);
        assert_eq!(got.definition_digest, def.digest);
        assert_eq!(got.checks.len(), 1);
        assert_eq!(got.checks[0].name, def.commands[0]);
        assert_eq!(got.checks[0].result, GateResult::Passed);
        assert_eq!(got.checks[0].issuer.as_deref(), Some("local"));
        assert!(got.duration_seconds.is_some());
        def.commands = vec!["test -f f".into(), "test -f missing".into(), "false".into()];
        let failed = execute_commands(&dir, &dir, &cand, &def).unwrap();
        assert_eq!(failed.result, GateResult::Failed);
        assert_eq!(failed.checks.len(), 2);
        assert_eq!(failed.checks[0].result, GateResult::Passed);
        assert_eq!(failed.checks[1].result, GateResult::Failed);
        assert_eq!(failed.checks[1].name, def.commands[1]);
        assert_eq!(failed.checks[1].issuer.as_deref(), Some("local"));
        assert_eq!(failed.commit, cand.commit);
        assert_eq!(failed.tree, cand.tree);
        assert_eq!(failed.definition_digest, def.digest);
        // #3790: the chair owns one warm-check strategy. The gate runs under
        // `slots`; the retired command/lane wrapper strategies no longer exist,
        // so no configured wrapper transforms a step.
        let ports = provenant_config::PortTable::read_for(Some(&dir), &dir).unwrap();
        assert_eq!(
            provenant_run::build::strategy(&ports.build).value.name,
            provenant_run::build::StrategyName::Slots
        );
        // The gate deadline covers admission and execution and still cleans up.
        def.commands = vec!["sleep 30".into()];
        def.timeout_seconds = 1;
        assert!(execute_commands(&dir, &dir, &cand, &def).is_err());
        let branch = format!("land-gate-{}-{}", &cand.commit[..12], std::process::id());
        let checkout = dir.join(ports.managed_writer_path(&branch).unwrap());
        let leftover = std::fs::read_dir(checkout.parent().unwrap())
            .unwrap()
            .count();
        assert_eq!(leftover, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
