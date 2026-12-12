//! Workflow leaves: review coverage, receipts and session checkpoints. The edge
//! gathers owner facts (run attempts, trusted actor, clock) and hands workflow
//! plain values; request JSON never supplies verified facts or authority.
use crate::Globals;
use crate::metadata::CatalogueArg;
use clap::{Args, Subcommand};
use provenant_core::{
    ActorId, AttemptId, CancelToken, Clock, DeliveryId, DurationMicros, ProjectId, Roots,
    UtcMicros, WaitBudget,
};
use provenant_os::clock::SystemClock;
use provenant_records::{
    CommandError, CommandResult, Outcome,
    warning::{CONFIG_KEY_IGNORED, Warning, warn},
    workflow::*,
};
use provenant_run::{AttemptReader, ExecutionContext, Request, RunStore};
use provenant_workflow::{
    bind::{self, ReviewClaim},
    coverage::{self, LegBlocker, ReviewContext, Status},
    receipt::{self, ReceiptInput},
    risk,
    session::{HostSessionId, SessionStore},
    store::{ReceiptStore, SaveContext},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{io, io::Read, path::Path};

const REQUEST_LIMIT: u64 = 256 * 1024;
const FACT_LIFETIME_SECONDS: u64 = 300;
const WAIT_SECONDS: u64 = 30;
/// A checkpoint larger than this draws a warning; smaller ones stay quiet even
/// under a tight project budget.
const CHECKPOINT_WARN_BYTES: u64 = 8 * 1024;

#[derive(Clone, Debug, Subcommand)]
pub enum Workflow {
    /// Check bound reviews against the receipt's risk tier.
    Review(Input),
    /// Show and save delivery receipts
    #[command(subcommand)]
    Receipt(Receipt),
    /// Save and show session checkpoints
    #[command(subcommand)]
    Session(Session),
}
#[derive(Clone, Debug, Args)]
pub struct Input {
    /// Request JSON file, or `-` for standard input.
    #[arg(long)]
    pub request: String,
}
#[derive(Clone, Debug, Subcommand)]
pub enum Receipt {
    /// Show a delivery receipt
    Show {
        /// Delivery ID
        delivery_id: DeliveryId,
    },
    /// Save a delivery receipt
    Save {
        /// Delivery ID
        delivery_id: DeliveryId,
        /// Zero creates the receipt; otherwise the stored revision.
        #[arg(long)]
        expected_revision: u64,
        #[command(flatten)]
        input: Input,
    },
}
#[derive(Clone, Debug, Subcommand)]
pub enum Session {
    /// Save a session checkpoint (up to 256 KiB); requires a checkout or --project
    Save {
        /// Session ID
        session_id: String,
        /// Markdown checkpoint file, or `-` for standard input.
        #[arg(long)]
        file: String,
        /// Chair harness client; falls back to active harness environment markers
        #[arg(long, value_parser = crate::install::harness_parser())]
        client: Option<provenant_records::Harness>,
        /// Replace the registered chair binding and record its previous identity
        #[arg(long)]
        rebind: bool,
        /// Scaffold the checkpoint template, prefilled from the previous revision;
        /// sections from --file win over the previous revision's sections
        #[arg(long)]
        from_template: bool,
    },
    /// Show a session checkpoint, one of its retained revisions or their list
    Show {
        /// Session ID
        session_id: String,
        /// Show this retained revision's text instead of the current one
        #[arg(long, catalog_u64_range = 1..)]
        rev: Option<u64>,
        /// List the retained revisions with their parents and hashes
        #[arg(long, conflicts_with = "rev")]
        revisions: bool,
    },
    /// Show what changed between a retained revision and the current checkpoint
    Diff {
        /// Session ID
        session_id: String,
        /// Revision to compare with the current checkpoint
        #[arg(catalog_u64_range = 1..)]
        rev: u64,
    },
    /// Hand this session to a fresh Claude session on a peer host
    #[command(long_about = HANDOFF_ABOUT)]
    Handoff(Box<Handoff>),
}
const HANDOFF_ABOUT: &str = "Hand this chair or task session to a fresh Claude session on a peer \
Fabric host that has opted in with `provenant config set fabric.accept_handoff true`; it is off \
by default and a peer that has not enabled it refuses with HANDOFF_DISABLED. The peer gets a generated prompt, not the transcript: the session checkpoint, each \
branch with its pushed commit, the lanes still running here and any notes. The peer checks the \
account against its own registrations, recreates each branch's worktree from origin, stores the \
prompt and opens Terminal running `claude` under that account.

Worktrees must be clean and pushed. --wip commits their tracked changes and pushes them first; \
--allow-dirty proceeds and lists them in the prompt. --dry-run prints the prompt and plan and \
sends nothing. The checkpoint is saved after the peer accepts. The owner lease moves, on both \
hosts, only when Terminal opened or --no-launch was given. If the peer stored the hand-off but \
Terminal did not open, the command fails with LAUNCH_FAILED, keeps the lease here and names the \
launch script to run on the peer.";
/// `workflow session handoff`. The binary composes it: it needs worktree and
/// peer owners that this crate does not hold.
#[derive(Clone, Debug, Args)]
pub struct Handoff {
    /// Peer host, by label or host ID
    #[arg(long)]
    pub to: String,
    /// Registered Claude account on the peer
    #[arg(long)]
    pub account: String,
    /// Add a line to the prompt (repeatable)
    #[arg(long = "note", value_name = "TEXT")]
    pub notes: Vec<String>,
    /// Send this file with the prompt (repeatable; 512 KiB in total)
    #[arg(long = "attach", value_name = "PATH")]
    pub attachments: Vec<std::path::PathBuf>,
    /// Use this Markdown file as the prompt body instead of the generated one
    #[arg(long, value_name = "PATH")]
    pub prompt_file: Option<std::path::PathBuf>,
    /// Neither read nor save the session checkpoint
    #[arg(long)]
    pub no_checkpoint: bool,
    /// Provider for the new session; only `claude` is supported
    #[arg(long, default_value = provenant_records::Harness::Claude.spec().identity.name)]
    pub provider: String,
    /// Model for the new session
    #[arg(long)]
    pub model: Option<String>,
    /// Commit and push dirty or unpushed worktrees as WIP first
    #[arg(long, conflicts_with = "allow_dirty")]
    pub wip: bool,
    /// Proceed with dirty or unpushed worktrees and list them in the prompt
    #[arg(long)]
    pub allow_dirty: bool,
    /// Print the prompt and plan without sending anything
    #[arg(long)]
    pub dry_run: bool,
    /// Deliver everything but do not open Terminal on the peer
    #[arg(long)]
    pub no_launch: bool,
    /// Source session ID; defaults to CLAUDE_CODE_SESSION_ID, then CLAUDE_SESSION_ID
    #[arg(long)]
    pub session_id: Option<String>,
    /// Source chair harness client; falls back to active harness environment markers
    #[arg(long, value_parser = crate::install::harness_parser())]
    pub client: Option<provenant_records::Harness>,
}
impl Workflow {
    pub fn path(&self) -> &'static str {
        match self {
            Self::Review(_) => "workflow review",
            Self::Receipt(Receipt::Show { .. }) => "workflow receipt show",
            Self::Receipt(Receipt::Save { .. }) => "workflow receipt save",
            Self::Session(Session::Save { .. }) => "workflow session save",
            Self::Session(Session::Show { .. }) => "workflow session show",
            Self::Session(Session::Diff { .. }) => "workflow session diff",
            Self::Session(Session::Handoff(_)) => "workflow session handoff",
        }
    }
    fn read_only(&self) -> bool {
        matches!(
            self,
            Self::Review(_)
                | Self::Receipt(Receipt::Show { .. })
                | Self::Session(Session::Show { .. })
                | Self::Session(Session::Diff { .. })
        )
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{message}")]
    Refused {
        code: &'static str,
        message: String,
        data: Value,
    },
    #[error("not found")]
    Missing,
    #[error(transparent)]
    Context(#[from] crate::fabric::EdgeError),
    #[error(transparent)]
    Store(#[from] provenant_workflow::store::StoreError),
    #[error(transparent)]
    Session(#[from] provenant_workflow::session::SessionError),
    #[error(transparent)]
    Run(#[from] provenant_run::RunError),
    #[error(transparent)]
    Time(#[from] provenant_core::TimeError),
    #[error(transparent)]
    Io(#[from] io::Error),
}
fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

#[derive(Deserialize, Serialize)]
struct ReviewInput {
    attempt_id: AttemptId,
    #[serde(flatten)]
    claim: ReviewClaim,
}
#[derive(Deserialize, Serialize)]
struct BlockerInput {
    reference: EvidenceRef,
    expires_at: UtcMicros,
}
#[derive(Deserialize, Serialize)]
struct ApprovalInput {
    actor_id: ActorId,
    evidence: EvidenceRef,
}
impl From<ApprovalInput> for UserApproval {
    fn from(a: ApprovalInput) -> Self {
        UserApproval {
            actor_id: a.actor_id,
            evidence: a.evidence,
        }
    }
}
#[derive(Deserialize, Serialize)]
struct ReviewRequest {
    /// Delivery ID
    delivery_id: DeliveryId,
    #[serde(default)]
    reviews: Vec<ReviewInput>,
    #[serde(default)]
    blockers: Vec<BlockerInput>,
}
#[derive(Deserialize, Serialize)]
struct RiskInput {
    factors: RiskFactors,
    tier: RiskTier,
    downgrade_approval: Option<ChairDowngrade>,
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum DecisionInput {
    Pending {},
    Accepted {
        reason: String,
        user_approval: Option<ApprovalInput>,
    },
    Abandoned {
        reason: String,
        user_approval: Option<ApprovalInput>,
    },
}
/// What a save names as its subject. A pull request is named by its number
/// and reviewed head only: the edge reads its repository and reviewed base
/// from the forge, and ignores any the request carries. `delta_from` names the
/// reviewed head a review of only the changes since reads the head against,
/// in place of the head's merge base with the branch it merges into.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SubjectRequest {
    Pr {
        number: u64,
        head: provenant_core::GitOid,
        #[serde(default)]
        delta_from: Option<provenant_core::GitOid>,
    },
    Document {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        path: provenant_records::PathWire,
        digest: provenant_core::Digest,
    },
}
#[derive(Deserialize, Serialize)]
struct SaveRequest {
    subject: SubjectRequest,
    authors: Vec<Author>,
    risk: RiskInput,
    #[serde(default)]
    reviews: Vec<ReviewInput>,
    #[serde(default)]
    blockers: Vec<BlockerInput>,
    decision: DecisionInput,
}

// Stdin reads have a real transport deadline.
#[allow(clippy::disallowed_methods)]
fn read_input(source: &str) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    if source == "-" {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(WAIT_SECONDS);
        bytes = provenant_os::sys::hook_io::read_stdin(REQUEST_LIMIT as usize, deadline)?;
    } else {
        std::fs::File::open(Path::new(source))?
            .take(REQUEST_LIMIT + 1)
            .read_to_end(&mut bytes)?;
    }
    if bytes.len() as u64 > REQUEST_LIMIT {
        return Err(invalid("input exceeds 256 KiB"));
    }
    Ok(bytes)
}
fn request<T: serde::de::DeserializeOwned + Serialize>(
    source: &str,
) -> Result<(T, Vec<provenant_records::InputWarning>), Error> {
    provenant_records::decode_input(source, &read_input(source)?)
        .map_err(|e| invalid(format!("invalid request: {e}")))
}

fn report_input_warnings(warnings: Vec<provenant_records::InputWarning>) {
    for warning in warnings {
        warn(
            Warning::new(
                CONFIG_KEY_IGNORED,
                warning.to_string(),
                provenant_records::warning::detected_source(CONFIG_KEY_IGNORED),
            )
            .subject(warning.key),
        );
    }
}

/// An advisory collected by an owner travels through the typed warning seam;
/// it is no longer duplicated into the command's data payload.
fn report_text_warning(message: impl Into<String>) {
    warn(Warning::new(
        provenant_records::warning::SESSION_ADVISORY,
        message,
        provenant_records::warning::detected_source(provenant_records::warning::SESSION_ADVISORY),
    ));
}

struct Edge {
    cwd: std::path::PathBuf,
    roots: Roots,
    project: ProjectId,
    actor: ActorId,
    clock: SystemClock,
    cancel: CancelToken,
}
impl Edge {
    fn budget(&self) -> Result<WaitBudget, Error> {
        Ok(WaitBudget::cli(self.clock.mono_now(), WAIT_SECONDS)?)
    }
    /// Bind each claim to run's verified attempt fact for this project.
    fn bind(
        &self,
        reviews: &[ReviewInput],
        subject: &Subject,
        delivery: DeliveryId,
    ) -> Result<Vec<ReviewFact>, Error> {
        if reviews.is_empty() {
            return Ok(vec![]);
        }
        let call = Request {
            clock: &self.clock,
            cancel: &self.cancel,
        };
        let store = RunStore::open(
            &ExecutionContext {
                state_root: self.roots.state.clone(),
                project_id: self.project,
                actor_id: self.actor,
                read_prompts: false,
            },
            &call,
        )?;
        let policy = ReviewPolicy::default();
        let catalogue =
            provenant_routing::Catalogue::bundled().map_err(|e| invalid(e.to_string()))?;
        reviews
            .iter()
            .map(|r| {
                let mut attempt = store.attempt(r.attempt_id, &call)?;
                if let Some(reviewer) = attempt.reviewer.as_mut() {
                    reviewer.family = catalogue_family(&catalogue, reviewer.model.as_deref());
                }
                bind::review_fact(&attempt, &r.claim, subject, delivery, &policy).map_err(|e| {
                    Error::Refused {
                        code: "REVIEW_UNBOUND",
                        message: format!("attempt {}: {e}", r.attempt_id),
                        data: Value::Null,
                    }
                })
            })
            .collect()
    }
    fn report(
        &self,
        receipt: &DeliveryReceipt,
        facts: &[ReviewFact],
        blockers: Vec<BlockerInput>,
    ) -> Result<coverage::ValidationReport, Error> {
        let paths = receipt.risk().changed_paths();
        if receipt.risk().downgrade_approval().is_some() && paths.is_empty() {
            return Err(invalid(
                "receipt downgrade has no recorded paths; re-save with workflow receipt save",
            ));
        }
        let config = crate::config_reads::read_for(&self.roots, "workflow")
            .map_err(|e| invalid(e.to_string()))?;
        let policy = config.domains.routing.review.workflow_risk_policy(paths);
        risk::validate(
            receipt.risk(),
            &policy,
            receipt.risk().downgrade_approval(),
            paths,
        )
        .map_err(|e| invalid(e.to_string()))?;
        let blockers: Vec<_> = blockers
            .into_iter()
            .map(|b| LegBlocker {
                reference: b.reference,
                expires_at: b.expires_at,
            })
            .collect();
        Ok(coverage::check(
            &ReviewContext {
                subject: receipt.subject(),
                authors: receipt.authors(),
                decision_makers: &[self.actor],
                risk: receipt.risk().tier(),
                now: self.clock.wall_now()?,
                policy: &ReviewPolicy::default(),
                blockers: &blockers,
            },
            facts,
        ))
    }
}

/// Model family from the routing catalogue for the observed `adapter/model`.
/// An adapter name is not a family: a model missing from the catalogue, or
/// listed without a family, stays unknown.
fn catalogue_family(
    catalogue: &provenant_routing::Catalogue,
    model: Option<&str>,
) -> Option<String> {
    let id = provenant_routing::ModelId::parse(model?).ok()?;
    catalogue.model(&id)?.family.clone()
}

fn execute(
    cmd: Workflow,
    globals: &Globals,
    roots: Roots,
    home: &Path,
    cwd: &Path,
) -> Result<Value, Error> {
    // Session reads resolve only an existing project binding. Fabric's writable
    // context would allocate host/project identity and a utility home here.
    if matches!(
        cmd,
        Workflow::Session(Session::Show { .. } | Session::Diff { .. })
    ) {
        let selected = globals.project.as_deref().unwrap_or(cwd);
        let selected =
            provenant_os::fs::canonicalize(selected).map_err(crate::fabric::EdgeError::from)?;
        return read_session(cmd, &roots, &selected);
    }
    let context = crate::fabric::Context::open(roots, home, cwd)?;
    if context.in_lane && matches!(cmd, Workflow::Session(Session::Save { .. })) {
        return Err(Error::Refused {
            code: "IN_LANE",
            message: "a lane cannot register or save a chair session".into(),
            data: Value::Null,
        });
    }
    if let Workflow::Session(Session::Save { session_id, .. }) = &cmd
        && globals.project.is_none()
    {
        let id = HostSessionId::parse(session_id).map_err(|e| invalid(e.to_string()))?;
        let bindings = provenant_config::registered_projects(&context.roots)
            .map_err(crate::fabric::EdgeError::from)?;
        for binding in bindings {
            if binding.project_id() == context.identity.project {
                continue;
            }
            if let Some(found) = SessionStore::new(
                context.roots.state.clone(),
                binding.project_id(),
                id.clone(),
            )
            .discovery()?
                && found.record.host == context.identity.host
            {
                return Err(Error::Refused {
                    code: "SESSION_PROJECT",
                    message: format!(
                        "session {session_id} is registered under project {} at {}; change to its checkout and run `provenant --project PATH workflow session save {session_id} --file FILE`, or explicitly select the intended project",
                        binding.project_id(),
                        binding.common_dir().display(),
                    ),
                    data: Value::Null,
                });
            }
        }
    }
    let actor = match &cmd {
        Workflow::Session(Session::Save { client, .. }) => {
            session_actor(&context, *client).map_err(|e| invalid(e.to_string()))?
        }
        _ => context.identity.inbox.actor,
    };
    let project = context.identity.project;
    let roots = context.roots;
    let edge = Edge {
        cwd: globals.project.as_deref().unwrap_or(cwd).to_owned(),
        roots,
        project,
        actor,
        clock: SystemClock::new(),
        cancel: CancelToken::new(),
    };
    match cmd {
        Workflow::Review(input) => {
            let (req, warnings): (ReviewRequest, _) = request(&input.request)?;
            let stored = ReceiptStore::new(edge.roots.state.clone(), project, req.delivery_id)
                .read()?
                .ok_or(Error::Missing)?;
            let facts = edge.bind(&req.reviews, stored.subject(), req.delivery_id)?;
            let report = edge.report(&stored, &facts, req.blockers)?;
            let data = serde_json::to_value(report).map_err(|e| invalid(e.to_string()))?;
            report_input_warnings(warnings);
            Ok(data)
        }
        Workflow::Receipt(Receipt::Show { delivery_id }) => {
            let stored = ReceiptStore::new(edge.roots.state.clone(), project, delivery_id)
                .read()?
                .ok_or(Error::Missing)?;
            Ok(serde_json::to_value(stored).map_err(|e| invalid(e.to_string()))?)
        }
        Workflow::Receipt(Receipt::Save {
            delivery_id,
            expected_revision,
            input,
        }) => {
            let (request, warnings) = request(&input.request)?;
            let data = save(&edge, delivery_id, expected_revision, request)?;
            report_input_warnings(warnings);
            Ok(data)
        }
        Workflow::Session(Session::Save {
            session_id,
            file,
            rebind,
            from_template,
            ..
        }) => {
            let id = HostSessionId::parse(&session_id).map_err(|e| invalid(e.to_string()))?;
            let input = read_input(&file)?;
            let keep = session_revisions(&edge.roots);
            let host = provenant_config::bind_host(&edge.roots)
                .map_err(|error| invalid(error.to_string()))?;
            let store = SessionStore::new(edge.roots.state.clone(), project, id)
                .with_chair(host, actor)
                .with_workspace(cwd.to_owned())
                .with_rebind(rebind)
                .with_revisions(keep);
            let (saved, text) = if from_template {
                let input = std::str::from_utf8(&input).map_err(|e| invalid(e.to_string()))?;
                let (saved, text) =
                    store.save_template(input, edge.budget()?, &edge.cancel, &edge.clock)?;
                (saved, text.into_bytes())
            } else {
                let saved =
                    store.save_revision(&input, edge.budget()?, &edge.cancel, &edge.clock)?;
                (saved, input)
            };
            for warning in saved.warnings {
                report_text_warning(warning);
            }
            let markdown = std::str::from_utf8(&text).unwrap_or_default();
            for warning in provenant_workflow::session::template_gaps(markdown) {
                report_text_warning(warning);
            }
            let references = checkpoint_references(markdown);
            let closed = std::thread::scope(|scope| {
                let tasks: Vec<_> = references
                    .iter()
                    .map(|&number| scope.spawn(move || (number, closed_reference(cwd, number))))
                    .collect();
                tasks
                    .into_iter()
                    .filter_map(|task| task.join().ok())
                    .filter_map(|(number, closed)| closed.then_some(number))
                    .collect::<Vec<_>>()
            });
            for warning in checkpoint_warnings(
                &text,
                checkpoint_soft_bytes(&edge.roots, &project),
                |number| closed.contains(&number),
            ) {
                report_text_warning(warning);
            }
            Ok(serde_json::json!({
                "project": project,
                "saved_bytes": text.len(),
                "limit_bytes": provenant_workflow::session::CHECKPOINT_LIMIT,
                "revision": saved.revision,
                "parent": saved.parent,
                "unchanged": saved.unchanged,
                "retained": saved.retained,
                "keep": keep,
            }))
        }
        Workflow::Session(Session::Show { .. } | Session::Diff { .. }) => unreachable_read(),
        Workflow::Session(Session::Handoff(_)) => Err(invalid(
            "workflow session handoff is composed by the Provenant binary",
        )),
    }
}

/// The project checkpoint budget in `[retention.projects.<project>]`: the
/// advisory soft budget, and the warning names it. A project without an entry,
/// or with a config that cannot be read, falls back to the shared default: the
/// warning must never fail or soften a save.
pub fn checkpoint_soft_bytes(roots: &Roots, project: &ProjectId) -> u64 {
    crate::config_reads::read_for(roots, "workflow")
        .ok()
        .and_then(|config| {
            config
                .retention
                .projects
                .get(&project.to_string())
                .map(|entry| entry.checkpoint_soft_bytes)
        })
        .unwrap_or_else(|| {
            provenant_config::ProjectRetentionSettings::default().checkpoint_soft_bytes
        })
}

/// Advisory only: failed or unavailable GitHub lookups leave the save intact.
fn checkpoint_warnings(
    text: &[u8],
    soft_bytes: u64,
    mut closed: impl FnMut(u64) -> bool,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if text.len() as u64 > soft_bytes.max(CHECKPOINT_WARN_BYTES) {
        warnings.push(format!("checkpoint is {} bytes (the soft budget is {soft_bytes}); rewrite current state rather than appending history", text.len()));
    }
    let refs = checkpoint_references(std::str::from_utf8(text).unwrap_or_default());
    let stale: Vec<_> = refs.into_iter().filter(|number| closed(*number)).collect();
    if !stale.is_empty() {
        let names = stale
            .iter()
            .map(|number| format!("#{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!("checkpoint names closed references {names}; rewrite current state rather than appending history"));
    }
    warnings
}

/// Recognise explicit PR and issue references, avoiding incidental numbers.
fn checkpoint_references(text: &str) -> Vec<u64> {
    let lower = text.to_ascii_lowercase();
    let mut found = Vec::new();
    for (i, _) in lower.char_indices() {
        if lower[..i]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '#')
        {
            continue;
        }
        let rest = &lower[i..];
        let Some(prefix) = [
            "pull request",
            "pull/",
            "issues/",
            "issue",
            "pr/",
            "pr",
            "#",
        ]
        .iter()
        .find(|prefix| rest.starts_with(**prefix)) else {
            continue;
        };
        let tail = if *prefix == "#" {
            &rest[1..]
        } else {
            let remainder = &rest[prefix.len()..];
            if remainder.starts_with('#') && prefix.ends_with(|c: char| c.is_alphanumeric()) {
                continue;
            }
            let tail = remainder.trim_start_matches([' ', ':']);
            tail.strip_prefix('#').unwrap_or(tail)
        };
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        let suffix = tail.get(digits..).unwrap_or_default();
        if (1..=6).contains(&digits)
            && !suffix
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            && !suffix
                .strip_prefix(['/', '.'])
                .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
            && let Ok(number) = tail[..digits].parse::<u64>()
            && number > 0
            && !found.contains(&number)
        {
            found.push(number);
            if found.len() == 8 {
                break;
            }
        }
    }
    found
}

fn closed_reference(cwd: &Path, number: u64) -> bool {
    use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination};
    use std::{ffi::OsString, time::Duration};
    let endpoint = format!("repos/{{owner}}/{{repo}}/issues/{number}");
    let argv: Vec<OsString> = ["gh", "api", endpoint.as_str(), "--jq", ".state"]
        .iter()
        .map(OsString::from)
        .collect();
    let mut options = ExecOptions::new(&argv, cwd, Duration::from_secs(2));
    options.stdout = StreamPolicy::Capture { limit: 128 };
    options.stderr = StreamPolicy::Discard;
    SystemExecutor::new(1)
        .ok()
        .and_then(|executor| executor.execute(options).ok())
        .is_some_and(|out| {
            !out.timed_out
                && out.termination == Termination::Exit(0)
                && out.stdout.bytes == b"closed\n"
        })
}

fn unreachable_read() -> Result<Value, Error> {
    Err(invalid("session reads require the read-only context"))
}

/// Use the same derivation as the chair's Fabric inbox.
pub fn session_actor(
    context: &crate::fabric::Context,
    client: Option<provenant_records::Harness>,
) -> Result<ActorId, String> {
    context
        .inbox_address(client)
        .map(|address| address.actor)
        .map_err(|e| e.to_string())
}

fn read_session(cmd: Workflow, roots: &Roots, cwd: &Path) -> Result<Value, Error> {
    use provenant_confinement::{UtilityBudget, UtilityRuntime};
    let git = provenant_os::git::git_executable().ok_or_else(|| invalid("Git unavailable"))?;
    let runtime = UtilityRuntime::read_only(git, roots.state.as_path())
        .map_err(|e| invalid(e.to_string()))?;
    let executor =
        provenant_os::exec::SystemExecutor::new(1).map_err(|error| invalid(error.to_string()))?;
    let budget = UtilityBudget::bounded(std::time::Duration::from_secs(5))
        .map_err(|e| invalid(e.to_string()))?;
    let location = runtime
        .project_location(&executor, cwd, budget, &CancelToken::new())
        .map_err(|e| invalid(e.to_string()))?
        .location;
    let project = provenant_config::lookup_project(roots, &location)
        .map_err(|e| invalid(e.to_string()))?
        .ok_or(Error::Missing)?
        .project_id();
    match cmd {
        Workflow::Session(Session::Show {
            session_id,
            rev,
            revisions,
        }) => {
            let id = HostSessionId::parse(&session_id).map_err(|e| invalid(e.to_string()))?;
            let store = SessionStore::new(roots.state.clone(), project, id);
            if revisions {
                let chain = store.revisions()?;
                if chain.is_empty() {
                    return Err(Error::Missing);
                }
                return Ok(serde_json::json!({ "revisions": chain }));
            }
            if let Some(rev) = rev {
                let found = store.read_revision(rev)?.ok_or(Error::Missing)?;
                return serde_json::to_value(found).map_err(|e| invalid(e.to_string()));
            }
            let checkpoint = store.read()?.ok_or(Error::Missing)?;
            let mut value = serde_json::to_value(checkpoint).map_err(|e| invalid(e.to_string()))?;
            // The current revision is context; unreadable history must not hide the text.
            value["revision"] = serde_json::json!(
                store
                    .revisions()
                    .ok()
                    .and_then(|chain| chain.last().map(|r| r.revision))
            );
            Ok(value)
        }
        Workflow::Session(Session::Diff { session_id, rev }) => {
            let id = HostSessionId::parse(&session_id).map_err(|e| invalid(e.to_string()))?;
            let diff = SessionStore::new(roots.state.clone(), project, id)
                .diff(rev)?
                .ok_or(Error::Missing)?;
            serde_json::to_value(diff).map_err(|e| invalid(e.to_string()))
        }
        _ => unreachable_read(),
    }
}
/// A pull request as the forge reports it.
struct ForgePullRequest {
    repository: provenant_core::RepoId,
    head: provenant_core::GitOid,
    /// The tip of the branch the pull request merges into.
    base_tip: provenant_core::GitOid,
}

/// Read pull request `number` of the checkout's repository from the forge.
fn forge_pull_request(cwd: &Path, number: u64) -> Result<ForgePullRequest, Error> {
    use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination};
    use std::{ffi::OsString, time::Duration};
    let executor = SystemExecutor::new(1).map_err(|e| invalid(e.to_string()))?;
    let argv: Vec<OsString> = [
        "gh",
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "url,headRefOid,baseRefOid",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let mut options = ExecOptions::new(&argv, cwd, Duration::from_secs(30));
    options.stdout = StreamPolicy::Capture { limit: 4096 };
    options.stderr = StreamPolicy::Capture { limit: 4096 };
    let out = executor
        .execute(options)
        .map_err(|e| invalid(e.to_string()))?;
    if out.timed_out || out.stdout.truncated || out.termination != Termination::Exit(0) {
        return Err(invalid("gh pr view failed"));
    }
    let metadata: Value =
        serde_json::from_slice(&out.stdout.bytes).map_err(|e| invalid(e.to_string()))?;
    let oid = |key: &str| {
        provenant_core::GitOid::parse(metadata[key].as_str().unwrap_or_default())
            .map_err(|e| invalid(format!("{key}: {e}")))
    };
    Ok(ForgePullRequest {
        repository: repository_of_url(metadata["url"].as_str().unwrap_or_default())?,
        head: oid("headRefOid")?,
        base_tip: oid("baseRefOid")?,
    })
}

/// The repository of a pull request URL, `https://host/owner/name/pull/N`.
fn repository_of_url(url: &str) -> Result<provenant_core::RepoId, Error> {
    let parts: Vec<_> = url
        .strip_prefix("https://")
        .unwrap_or_default()
        .split('/')
        .collect();
    match parts.as_slice() {
        [host, owner, name, "pull", _] if [host, owner, name].iter().all(|p| !p.is_empty()) => {
            Ok(forge_repository_id(host, &format!("{owner}/{name}")))
        }
        _ => Err(invalid("pull request URL names no repository")),
    }
}

/// Run `read` against the checkout's repository through the read-only Git utility.
fn with_git_reads<T>(
    cwd: &Path,
    host_state: &Path,
    cancel: &CancelToken,
    read: impl FnOnce(
        &mut dyn FnMut(provenant_confinement::GitRead) -> Result<Vec<u8>, Error>,
    ) -> Result<T, Error>,
) -> Result<T, Error> {
    use provenant_confinement::{UtilityBudget, UtilityRuntime, run_read_utility};
    use provenant_os::exec::{SystemExecutor, Termination};
    let executor = SystemExecutor::new(1).map_err(|e| invalid(e.to_string()))?;
    let git = provenant_os::git::git_executable().ok_or_else(|| invalid("Git unavailable"))?;
    let runtime = UtilityRuntime::read_only(git, host_state).map_err(|e| invalid(e.to_string()))?;
    let budget = UtilityBudget::bounded(std::time::Duration::from_secs(30))
        .map_err(|e| invalid(e.to_string()))?;
    let repo = runtime
        .open_read_repo(&executor, cwd, budget, cancel)
        .map_err(|e| invalid(e.to_string()))?;
    read(&mut |operation| {
        let out = run_read_utility(&executor, operation, &repo, &runtime, budget, cancel)
            .map_err(|e| invalid(e.to_string()))?;
        if out.timed_out || out.stdout.truncated || out.termination != Termination::Exit(0) {
            return Err(invalid(
                "Git read failed; fetch the PR base and head commits",
            ));
        }
        Ok(out.stdout.bytes)
    })
}

/// The subject a save records. The request names a pull request and its
/// head; the forge and the checkout supply its repository and the base its
/// head was read against, so a request cannot choose the repository it
/// approves in. Only a delta review names its base, the reviewed head, and
/// landing honours it only when a review that covers that head stands. A stored subject at the
/// same head was resolved by an earlier save and is kept.
fn resolve_subject(
    cwd: &Path,
    host_state: &Path,
    request: SubjectRequest,
    stored: Option<&DeliveryReceipt>,
    cancel: &CancelToken,
) -> Result<Subject, Error> {
    let (number, head, delta_from) = match request {
        SubjectRequest::Pr {
            number,
            head,
            delta_from,
        } => (number, head, delta_from),
        SubjectRequest::Document {
            extra,
            path,
            digest,
        } => {
            return Ok(Subject::Document {
                extra,
                path,
                digest,
            });
        }
    };
    if let Some(receipt) = stored
        && matches!(receipt.subject(), Subject::Pr { number: n, head: h, base, .. }
            if *n == number && *h == head && delta_from.is_none_or(|from| from == *base))
    {
        return Ok(receipt.subject().clone());
    }
    let pull = forge_pull_request(cwd, number)
        .map_err(|e| invalid(format!("cannot establish the PR's base: {e}")))?;
    if pull.head != head {
        return Err(invalid("PR head differs from receipt subject"));
    }
    let base = match delta_from {
        Some(from) => from,
        None => with_git_reads(cwd, host_state, cancel, |read| {
            reviewed_base(pull.base_tip, head, read)
        })
        .map_err(|e| invalid(format!("cannot establish the PR's base: {e}")))?,
    };
    Ok(Subject::Pr {
        extra: Default::default(),
        repository: pull.repository,
        number,
        head,
        base,
    })
}

/// The base a pull request's head is read against: its merge base with the
/// branch it merges into. For a stack member that is the head of the branch
/// below.
fn reviewed_base(
    base_tip: provenant_core::GitOid,
    head: provenant_core::GitOid,
    read: &mut dyn FnMut(provenant_confinement::GitRead) -> Result<Vec<u8>, Error>,
) -> Result<provenant_core::GitOid, Error> {
    let merge = read(provenant_confinement::GitRead::MergeBase {
        left: base_tip,
        right: head,
    })?;
    let merge = std::str::from_utf8(&merge).map_err(|e| invalid(e.to_string()))?;
    provenant_core::GitOid::parse(merge.trim()).map_err(|e| invalid(e.to_string()))
}

/// Every path a pull request changes from its reviewed base, including both
/// names of renames.
fn diff_paths(
    base: provenant_core::GitOid,
    head: provenant_core::GitOid,
    read: &mut dyn FnMut(provenant_confinement::GitRead) -> Result<Vec<u8>, Error>,
) -> Result<Vec<String>, Error> {
    // ChangedPaths uses --no-renames: both deleted and added names survive.
    let bytes = read(provenant_confinement::GitRead::ChangedPaths { base, head })?;
    let text = std::str::from_utf8(&bytes).map_err(|e| invalid(e.to_string()))?;
    if !text.is_empty() && !text.ends_with('\0') {
        return Err(invalid("incomplete changed path list"));
    }
    let mut paths: Vec<_> = text.split_terminator('\0').map(str::to_owned).collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Only sub-terminal PR saves can gain a stricter tier from a path floor.
fn save_changed_paths(
    subject: &Subject,
    tier: provenant_records::workflow::RiskTier,
    is_downgrade: bool,
    stored: Option<&DeliveryReceipt>,
    read: impl FnOnce() -> Result<Vec<String>, Error>,
) -> Result<(Vec<String>, Vec<String>), Error> {
    use provenant_records::workflow::RiskTier;
    if !matches!(subject, Subject::Pr { .. }) || tier == RiskTier::Terminal {
        return Ok((Vec::new(), Vec::new()));
    }
    if let Some(receipt) = stored
        && receipt.subject() == subject
        && !receipt.risk().changed_paths().is_empty()
    {
        return Ok((receipt.risk().changed_paths().to_vec(), Vec::new()));
    }
    match read() {
        Ok(paths) => Ok((paths, Vec::new())),
        Err(error) if is_downgrade => Err(invalid(format!(
            "cannot establish paths for downgrade: {error}"
        ))),
        Err(error) => Ok((
            Vec::new(),
            vec![format!(
                "cannot record PR changed paths; keeping chosen tier: {error}"
            )],
        )),
    }
}

fn save(
    edge: &Edge,
    delivery: DeliveryId,
    expected: u64,
    req: SaveRequest,
) -> Result<Value, Error> {
    let now = edge.clock.wall_now()?;
    let config = crate::config_reads::read_for(&edge.roots, "workflow")
        .map_err(|e| invalid(e.to_string()))?;
    let store = ReceiptStore::new(edge.roots.state.clone(), edge.project, delivery);
    // A retired receipt is replaced by this save; it has nothing to reuse.
    let stored = match store.read() {
        Err(provenant_workflow::store::StoreError::Retired { .. }) => None,
        stored => stored?,
    };
    let subject = resolve_subject(
        &edge.cwd,
        edge.roots.state.as_path(),
        req.subject,
        stored.as_ref(),
        &edge.cancel,
    )?;
    let initial_policy = config.domains.routing.review.workflow_risk_policy(&[]);
    let is_downgrade = req.risk.tier < risk::minimum(&req.risk.factors, &initial_policy);
    let (changed_paths, warnings) = save_changed_paths(
        &subject,
        req.risk.tier,
        is_downgrade,
        stored.as_ref(),
        || match &subject {
            Subject::Pr { base, head, .. } => with_git_reads(
                &edge.cwd,
                edge.roots.state.as_path(),
                &edge.cancel,
                |read| diff_paths(*base, *head, read),
            ),
            Subject::Document { .. } => Ok(Vec::new()),
        },
    )?;
    let policy = config
        .domains
        .routing
        .review
        .workflow_risk_policy(&changed_paths);
    if !matches!(subject, Subject::Pr { .. })
        && req.risk.tier < risk::minimum(&req.risk.factors, &policy)
    {
        return Err(invalid(
            "cannot downgrade a non-PR subject: no diffable commits to establish boundary floors",
        ));
    }
    let downgrade = req.risk.downgrade_approval;
    let risk = risk::assess(
        req.risk.factors,
        req.risk.tier,
        &policy,
        downgrade.as_ref(),
        &changed_paths,
    )
    .map_err(|e| invalid(e.to_string()))?;
    let mut candidate = receipt::new(
        ReceiptInput {
            delivery_id: delivery,
            project_id: edge.project,
            subject: subject.clone(),
            authors: req.authors,
            risk,
        },
        now,
        &policy,
        &ReviewPolicy::default(),
        downgrade.as_ref(),
    )
    .map_err(|e| invalid(e.to_string()))?;
    let facts = edge.bind(&req.reviews, &subject, delivery)?;
    candidate = candidate
        .with_review_attempts(facts.iter().map(|f| f.attempt_id).collect())
        .map_err(|e| invalid(e.to_string()))?;
    let earliest_blocker = req.blockers.iter().map(|b| b.expires_at).min();
    let decision_at = edge.clock.wall_now()?;
    let record = |e: RecordError| invalid(e.to_string());
    candidate = match req.decision {
        DecisionInput::Pending {} => candidate,
        DecisionInput::Accepted {
            reason,
            user_approval,
        } => {
            let report = edge.report(&candidate, &facts, req.blockers)?;
            if report.status != Status::Passed {
                return Err(Error::Refused {
                    code: "REVIEW_INCOMPLETE",
                    message: "review coverage does not support acceptance".into(),
                    data: serde_json::to_value(report).unwrap_or(Value::Null),
                });
            }
            let approval = user_approval.map(UserApproval::from);
            candidate
                .with_decision(decision_at, |ctx| {
                    Decision::accept(ctx, edge.actor, decision_at, reason, approval.as_ref())
                })
                .map_err(record)?
        }
        DecisionInput::Abandoned {
            reason,
            user_approval,
        } => {
            let approval = user_approval.map(UserApproval::from);
            candidate
                .with_decision(decision_at, |ctx| {
                    Decision::abandon(ctx, edge.actor, decision_at, reason, approval.as_ref())
                })
                .map_err(record)?
        }
    };
    let mut valid_until = now.checked_add(DurationMicros::from_seconds(FACT_LIFETIME_SECONDS)?)?;
    if let Some(blocker) = earliest_blocker {
        valid_until = valid_until.min(blocker);
    }
    let saved = store.save(
        &candidate,
        expected,
        SaveContext {
            subject: &subject,
            valid_until,
            risk_policy: &policy,
            downgrade_approval: downgrade.as_ref(),
            changed_paths: &changed_paths,
        },
        edge.budget()?,
        &edge.cancel,
        &edge.clock,
    )?;
    #[derive(Serialize)]
    struct Saved {
        receipt: DeliveryReceipt,
        clock_regression: Option<bool>,
    }
    for warning in warnings {
        report_text_warning(warning);
    }
    serde_json::to_value(Saved {
        receipt: saved.receipt,
        clock_regression: saved.clock_regression.map(|_| true),
    })
    .map_err(|e| invalid(e.to_string()))
}

fn classify(error: &Error) -> (Outcome, &'static str) {
    use provenant_workflow::store::StoreError as S;
    match error {
        Error::Invalid(_) => (Outcome::Invalid, "INVALID"),
        Error::Refused { code, .. } => (Outcome::Refused, code),
        Error::Missing => (Outcome::Failed, "MISSING"),
        Error::Store(S::Conflict { .. } | S::StaleSubject | S::Expired) => {
            (Outcome::Refused, "CONFLICT")
        }
        Error::Store(S::Retired { .. }) => (Outcome::Refused, "RECEIPT_RETIRED"),
        Error::Store(
            S::Malformed(_) | S::InvalidCandidate(_) | S::Version | S::Limit | S::Risk(_),
        ) => (Outcome::Invalid, "INVALID"),
        Error::Store(S::Cancelled) => (Outcome::Cancelled, "CANCELLED"),
        Error::Store(S::Deadline | S::Contention) => (Outcome::Timeout, "TIMEOUT"),
        Error::Session(provenant_workflow::session::SessionError::TooLarge) => {
            (Outcome::Invalid, "INVALID")
        }
        Error::Session(provenant_workflow::session::SessionError::History) => {
            (Outcome::Failed, "HISTORY")
        }
        Error::Session(provenant_workflow::session::SessionError::DiscoveryIdentity) => {
            (Outcome::Refused, "IDENTITY")
        }
        _ => (Outcome::Error, "IO"),
    }
}

/// Plain text for the revision views: a retained checkpoint as written, the
/// revision list one per line and a diff as a unified diff. Everything else
/// uses the generic rendering.
fn human_text(command: &str, data: &Value) -> String {
    let with_newline = |text: &str| {
        if text.ends_with('\n') {
            text.to_owned()
        } else {
            format!("{text}\n")
        }
    };
    match command {
        "workflow session save" => with_newline(&crate::terse(data)),
        "workflow session diff" => match data["text"].as_str() {
            Some("") => "no differences\n".to_owned(),
            Some(text) => with_newline(text),
            None => crate::terse(data),
        },
        "workflow session show" if data["revision"].is_object() => data["markdown"]
            .as_str()
            .map_or_else(|| crate::terse(data), with_newline),
        "workflow session show" if data["revisions"].is_array() => data["revisions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                let parent = r["parent"]
                    .as_u64()
                    .map_or_else(|| "none".to_owned(), |p| p.to_string());
                let hash = r["sha256"].as_str().unwrap_or_default();
                format!(
                    "{} parent={parent} {hash} {} bytes {}\n",
                    r["revision"],
                    r["bytes"],
                    r["saved_at"].as_str().unwrap_or_default()
                )
            })
            .collect(),
        _ => crate::terse(data),
    }
}

/// How many revisions a session checkpoint keeps, from `[retention]`. Every
/// path that saves a checkpoint applies it. An unreadable config must not stop
/// a checkpoint from being saved, so it falls back to the default.
pub fn session_revisions(roots: &Roots) -> u64 {
    crate::config_reads::read_for(roots, "workflow")
        .map_or(provenant_workflow::session::REVISIONS_DEFAULT, |config| {
            config.retention.session_revisions
        })
}

#[allow(
    clippy::disallowed_methods,
    reason = "the binary edge's output seam writes the command result to stdout and diagnostics to stderr"
)]
pub fn run(
    cmd: Workflow,
    globals: &Globals,
    roots: &Roots,
    home: &Path,
    cwd: &Path,
    session_warnings: impl FnOnce() -> Vec<String>,
) -> u8 {
    let command = cmd.path();
    let read_only = cmd.read_only();
    let result = execute(cmd, globals, roots.clone(), home, cwd);
    let mut out = match result {
        Ok(data) => CommandResult::new(command, Outcome::Ok, data),
        Err(error) => {
            let (status, code) = classify(&error);
            let data = match &error {
                Error::Refused { data, .. } => data.clone(),
                _ => Value::Null,
            };
            let repair: String = match code {
                "INVALID" => "Correct the invalid argument and rerun the command.".into(),
                "CONFLICT" | "RECEIPT_RETIRED" => {
                    "Reread the current checkpoint and retry with its latest revision.".into()
                }
                "TIMEOUT" => "Wait for the current operation to settle, then retry.".into(),
                "CANCELLED" => "The operation was cancelled; reissue it when ready.".into(),
                "MISSING" => "Run `provenant workflow session show` to list available records.".into(),
                "HISTORY" => {
                    "Inspect `provenant workflow session show` and select a checkpoint that is present."
                        .into()
                }
                "IDENTITY" => "Run from a project directory with a registered identity.".into(),
                "IO" => "Inspect the reported I/O error, resolve it, then retry.".into(),
                "IN_LANE" => {
                    "Run `provenant workflow session save` from the chair host, not inside a lane."
                        .into()
                }
                "SESSION_PROJECT" => "Change to the session's project checkout and rerun `provenant --project PATH workflow session save`.".into(),
                "REVIEW_UNBOUND" => {
                    "Bind the review to its attempt, then rerun `provenant workflow receipt save`."
                        .into()
                }
                other => format!(
                    "Resolve the {other} refusal described in the message, then retry the command."
                ),
            };
            let mut out = CommandResult::new(command, status, data);
            out.error = Some(CommandError::new(
                code,
                error.to_string(),
                None,
                vec![provenant_records::command_result::NextStep::condition(
                    repair,
                )],
            ));
            out
        }
    };
    if command == "workflow session save" && out.error.is_none() {
        for warning in session_warnings() {
            report_text_warning(warning);
        }
    }
    // Incomplete or failed coverage is a result, not an error.
    if command == "workflow review"
        && out.error.is_none()
        && out.data.get("status").and_then(Value::as_str) != Some("passed")
    {
        out.status = Outcome::Failed;
    }
    let human = if out.error.is_none() {
        human_text(command, &out.data)
    } else {
        String::new()
    };
    // A chair reading its own checkpoint needs the whole text, not the
    // compact fallback's bounded rows. JSON stays an independent transport and
    // an explicit --full keeps the same complete human view.
    let mode = if command == "workflow session show" && !globals.json {
        crate::RenderMode::Human {
            text: &human,
            read_only,
            summary: None,
        }
    } else {
        globals.render_mode(&human, read_only, None)
    };
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    match crate::render_command_result(
        &mut out,
        mode,
        |_| Err(io::Error::other("result too large")),
        crate::OverflowPolicy::Refuse,
    ) {
        Ok(status) => crate::exit_status(&status),
        Err(_) => 3,
    }
}

#[cfg(test)]
mod tests {
    fn risk_input() -> super::RiskInput {
        serde_json::from_value(serde_json::json!({
            "factors": {"blast_radius":"local", "reversibility":"easy",
                "data_sensitivity":"public", "migration":"none", "oracle_quality":"weak",
                "external_effects":"none", "critical_surface":"none"},
            "tier":"routine", "downgrade_approval": null
        }))
        .unwrap()
    }

    // Spec: docs/specs/routing.md#pinned-review-selection
    #[test]
    fn real_diff_boundary_omitted_from_input_still_gets_floor() {
        use provenant_confinement::GitRead;
        use provenant_records::workflow::RiskTier;
        let input = risk_input(); // No caller path list exists.
        let base = provenant_core::GitOid::Sha1([1; 20]);
        let head = provenant_core::GitOid::Sha1([2; 20]);
        let merge = provenant_core::GitOid::Sha1([3; 20]);
        let mut read = |op| match op {
            GitRead::MergeBase { left, right } => {
                assert_eq!((left, right), (base, head));
                Ok(format!("{merge}\n").into_bytes())
            }
            GitRead::ChangedPaths { base, head: actual } => {
                assert_eq!((base, actual), (merge, head));
                // The old boundary name and its new name both enter policy.
                Ok(b"src/credentials/store.rs\0src/plain.rs\0".to_vec())
            }
            _ => panic!("unexpected Git operation"),
        };
        let reviewed = super::reviewed_base(base, head, &mut read).unwrap();
        let paths = super::diff_paths(reviewed, head, &mut read).unwrap();
        let floor = provenant_routing::ReviewFloor {
            paths: vec!["src/credentials/**".into()],
            tier: "crucial".into(),
            lenses: vec!["correctness-spec".into()],
            hard: true,
        };
        let review = provenant_routing::ReviewConfig::default()
            .with_project_floors([("fixture_boundary".into(), floor)].into_iter().collect())
            .unwrap();
        let policy = review.workflow_risk_policy(&paths);
        assert_eq!(
            policy.boundary_floors["src/credentials/store.rs"],
            RiskTier::Crucial
        );
        assert!(matches!(
            provenant_workflow::risk::assess(input.factors, input.tier, &policy, None, &paths),
            Err(provenant_workflow::risk::RiskError::BoundaryPath(_))
        ));
    }

    #[test]
    fn removing_bundled_floor_allows_chair_downgrade() {
        use provenant_records::workflow::ChairDowngrade;
        let input = risk_input();
        let paths = vec!["src/credentials/store.rs".into()];
        let mut review = provenant_routing::ReviewConfig::default();
        review.floors.remove("security");
        let policy = review.workflow_risk_policy(&paths);
        let approval = ChairDowngrade {
            actor_id: provenant_core::ActorId::from_bytes([1; 16]),
            evidence: provenant_records::workflow::EvidenceRef {
                extra: Default::default(),
                path: provenant_records::PathWire::from_relative(
                    &provenant_core::RelativePath::parse("authority/approval.json").unwrap(),
                )
                .unwrap(),
                digest: provenant_core::Digest::from_bytes([2; 32]),
            },
            reason: "owner removed this floor".into(),
        };
        assert!(
            provenant_workflow::risk::assess(
                input.factors,
                input.tier,
                &policy,
                Some(&approval),
                &paths
            )
            .is_ok()
        );
    }

    #[test]
    fn checkpoint_advisories_are_soft_and_ignore_unavailable_references() {
        let large = vec![b'x'; 8 * 1024 + 1];
        assert!(
            super::checkpoint_warnings(&large, 2048, |_| false)[0].contains("soft budget is 2048")
        );
        assert!(
            super::checkpoint_warnings(b"Current PR #12 and issue #13", 2048, |n| n == 13)[0]
                .contains("#13")
        );
        assert!(
            super::checkpoint_warnings(b"Current PR #12 and issue #13", 2048, |_| false).is_empty()
        );
        // Between the project budget and the 8 KiB warning size, nothing is said.
        assert!(super::checkpoint_warnings(&vec![b'x'; 4096], 2048, |_| false).is_empty());
        assert!(super::checkpoint_warnings(&vec![b'x'; 8 * 1024], 2048, |_| false).is_empty());
        // A raised project budget keeps its saves quiet until it is exceeded,
        // and the warning then names the configured budget, not the default.
        assert!(super::checkpoint_warnings(&large, 32 * 1024, |_| false).is_empty());
        let over = vec![b'x'; 32 * 1024 + 1];
        assert!(
            super::checkpoint_warnings(&over, 32 * 1024, |_| false)[0]
                .contains("soft budget is 32768")
        );
        assert_eq!(
            super::checkpoint_references("é PR #12, issue #13, pull/14, issues/15; PR #12"),
            vec![12, 13, 14, 15]
        );
        assert!(!super::closed_reference(
            std::path::Path::new("/nonexistent-provenant-checkpoint-project"),
            12
        ));
    }
    #[test]
    fn checkpoint_references_reject_headings_dates_and_partial_numbers() {
        let text = "# 2026-10-29\n## 42 succeeded\n# 20 lanes\n#2026-10-29 #2026/10/29 #2026.10.29\nword#19 x_#20 pr#25 issue#26 #21suffix #22_foo #1234567\nPR # 23 issue #24-10\nOpen #31, PR #32; issue #33 and pull/34.";
        assert_eq!(super::checkpoint_references(text), vec![31, 32, 33, 34]);
        assert_eq!(
            super::checkpoint_references("#1 (#2) issue #3 PR #4"),
            vec![1, 2, 3, 4]
        );
    }
    use super::catalogue_family;
    use provenant_routing::Catalogue;

    #[test]
    fn request_warnings_name_the_source_and_flattened_review_key() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("review.json");
        let delivery = provenant_core::DeliveryId::from_bytes([1; 16]);
        let attempt = provenant_core::AttemptId::from_bytes([2; 16]);
        let value = serde_json::json!({
            "delivery_id": delivery,
            "reviews": [{"attempt_id":attempt,"lens":"correctness","verdict":"approve","tier":"senior","future":true}],
            "typo":false
        });
        std::fs::write(&source, serde_json::to_vec(&value).unwrap()).unwrap();
        let (input, warnings): (super::ReviewRequest, _) =
            super::request(source.to_str().unwrap()).unwrap();
        assert_eq!(input.reviews[0].claim.lens, "correctness");
        assert_eq!(
            warnings.iter().map(|w| w.key.as_str()).collect::<Vec<_>>(),
            ["reviews[0].future", "typo"]
        );
        assert!(
            warnings
                .iter()
                .all(|w| w.source == source.to_str().unwrap())
        );
        let invalid = serde_json::json!({"status":"accepted","reason":"ok","user_approval":false});
        assert!(serde_json::from_value::<super::DecisionInput>(invalid).is_err());
    }

    /// Spec: docs/specs/cli.md#warnings-are-typed-values
    #[test]
    fn discovery_warning_uses_the_typed_warning_seam() {
        let ((), warnings) = provenant_records::warning::capture(|| {
            super::report_text_warning(
                "repeat the same command (including --rebind) to repair discovery",
            );
        });
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].code.as_ref(),
            provenant_records::warning::SESSION_ADVISORY.as_str()
        );
    }

    /// Spec: docs/specs/cli.md#warnings-are-typed-values
    #[test]
    fn session_warnings_are_reported_once_each() {
        let disk = "Disk pressure: 1 byte free; run `provenant disk report` or `provenant gc`.";
        let project = "working directory resolves to /cwd, but --project resolves to /project; saving the checkpoint under the selected project";
        for observed in [
            Vec::new(),
            vec![disk.to_owned()],
            vec![disk.to_owned(), project.to_owned()],
        ] {
            let ((), warnings) = provenant_records::warning::capture(|| {
                for warning in observed.clone() {
                    super::report_text_warning(warning);
                }
            });
            assert_eq!(warnings.len(), observed.len());
            for (reported, expected) in warnings.iter().zip(&observed) {
                assert_eq!(reported.message, *expected);
            }
        }
    }

    #[test]
    fn family_comes_from_the_catalogue_and_is_unknown_otherwise() {
        let catalogue = Catalogue::bundled().unwrap();
        let known = catalogue
            .models()
            .iter()
            .find(|entry| entry.family.is_some())
            .expect("a catalogue model with a family");
        assert_eq!(
            catalogue_family(&catalogue, Some(known.model.as_str())),
            known.family
        );
        // A bare adapter name, an unlisted model and a missing model are unknown.
        assert_eq!(catalogue_family(&catalogue, Some("codex")), None);
        assert_eq!(
            catalogue_family(&catalogue, Some("codex/not-a-model")),
            None
        );
        assert_eq!(catalogue_family(&catalogue, None), None);
    }
}
