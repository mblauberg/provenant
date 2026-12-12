//! Binary edge for checks: capture roots once, then render the owner's page.
use crate::{emit, fail, roots};
use provenant_cli::{
    Check, Globals,
    check::{CheckError, CheckPage, GitContext},
};
use provenant_config::{PortCommandDisposition, PortTable, Release, Targets};
use provenant_core::CancelToken;
use provenant_os::exec::SystemExecutor;
use provenant_os::fs;
use provenant_records::Layer;
use provenant_records::{
    CanonicalV1, CommandResult, Finding, Outcome, PathWire,
    warning::{Warning, warn},
};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
#[derive(Debug, Error)]
enum Error {
    #[error(transparent)]
    Check(#[from] CheckError),
    #[error(transparent)]
    Root(#[from] roots::RootError),
    #[error(transparent)]
    Config(#[from] provenant_config::ConfigError),
    #[error(transparent)]
    Install(#[from] provenant_config::InstallError),
    #[error(transparent)]
    Filesystem(#[from] fs::FsError),
    #[error("cannot prepare check context")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Utility(#[from] provenant_confinement::utility::UtilityError),
    #[error(transparent)]
    Exec(#[from] provenant_os::exec::ExecError),
    #[error(transparent)]
    Writing(#[from] provenant_workflow::writing::WritingError),
    #[error(transparent)]
    Port(#[from] ReleasePortFailure),
}
#[derive(Debug, Error)]
enum ReleasePortFailure {
    #[error("release port is disabled")]
    Disabled,
    #[error("release command returned {0}")]
    Command(&'static str),
    #[error("release command returned incomplete or truncated output")]
    Incomplete,
    #[error("release command returned invalid finding JSON")]
    InvalidOutput,
    #[error("cannot record release command evidence")]
    Evidence,
    #[error("release command evidence is visible but durability is unconfirmed: {0}")]
    EvidenceVisible(String),
    #[error("cannot start release command executor")]
    Executor,
}
impl Error {
    fn outcome(&self) -> Outcome {
        match self {
            Self::Check(error) => error.outcome(),
            Self::Port(_) => Outcome::Unavailable,
            Self::Writing(
                provenant_workflow::writing::WritingError::Invalid(_)
                | provenant_workflow::writing::WritingError::Rules
                | provenant_workflow::writing::WritingError::RulesLimit,
            ) => Outcome::Invalid,
            Self::Root(roots::RootError::Checkout | roots::RootError::State(_)) => Outcome::Invalid,
            _ => Outcome::Error,
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseCommandOutput {
    findings: Vec<ReleaseCommandFinding>,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseCommandFinding {
    rule: String,
    path: PathWire,
    line: usize,
    message: String,
}

enum Inspectable {
    Writing {
        paths: Vec<PathBuf>,
        rules: provenant_cli::Rules,
        page: provenant_cli::Page,
    },
    Config(provenant_cli::Page),
    Install {
        source: Option<PathBuf>,
        page: provenant_cli::Page,
    },
    Release {
        base: Option<String>,
        head: Option<String>,
        page: provenant_cli::Page,
    },
}

#[derive(serde::Serialize)]
struct AgentToolchainCheck {
    source: &'static str,
    digest: provenant_records::FileDigest,
    warning: Option<&'static str>,
}

fn installed_agent_bytes(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let Some(name) = path.file_name() else {
        return Ok(None);
    };
    let directory = match fs::Directory::open_anchor(parent) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match directory.read_stable(name, 1024 * 1024) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn plist_path(bytes: &[u8]) -> Option<OsString> {
    let text = std::str::from_utf8(bytes).ok()?;
    let value = text
        .split_once("<key>PATH</key>")?
        .1
        .trim_start()
        .strip_prefix("<string>")?
        .split_once("</string>")?
        .0;
    let mut decoded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some((before, escaped)) = rest.split_once('&') {
        decoded.push_str(before);
        let (entity, tail) = escaped.split_once(';')?;
        decoded.push(match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            _ => return None,
        });
        rest = tail;
    }
    decoded.push_str(rest);
    Some(decoded.into())
}

fn systemd_path(bytes: &[u8]) -> Option<OsString> {
    let text = std::str::from_utf8(bytes).ok()?;
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix("Environment=\"PATH=")?.strip_suffix('"'))?;
    let mut decoded = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => decoded.push(chars.next()?),
            '%' if chars.clone().next() == Some('%') => {
                chars.next();
                decoded.push('%');
            }
            _ => decoded.push(character),
        }
    }
    Some(decoded.into())
}

fn check_installed_agent_path(
    source: &'static str,
    path: &Path,
    home: &Path,
    worktree: &Path,
    format: fn(&[u8]) -> Option<OsString>,
) -> Result<Option<AgentToolchainCheck>, Error> {
    let Some(bytes) = installed_agent_bytes(path)? else {
        return Ok(None);
    };
    let Some(path) = format(&bytes) else {
        return Ok(None);
    };
    let environment = [(OsString::from("PATH"), path)];
    let warning =
        match provenant_run::trusted_lane_toolchain_diagnostic(home, worktree, &environment, &[]) {
            Ok(()) => None,
            Err(
                warning @ ("path_missing"
                | "path_duplicated"
                | "path_entry_relative"
                | "path_entry_writable"
                | "rustc_not_rustup_shim"
                | "rustc_path_unresolvable"
                | "rustc_not_on_path"),
            ) => Some(warning),
            Err(_) => None,
        };
    Ok(Some(AgentToolchainCheck {
        source,
        digest: CanonicalV1::file_digest(&bytes),
        warning,
    }))
}

fn installed_agent_toolchain_checks(
    home: &Path,
    worktree: &Path,
    state: &Path,
) -> Result<Vec<AgentToolchainCheck>, Error> {
    let mut checks = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(path) = provenant_config::peer_agent_plist(state)
            && let Some(check) =
                check_installed_agent_path("peer-agent", &path, home, worktree, plist_path)?
        {
            checks.push(check);
        }
        if let Some(path) = provenant_config::tick_agent_plist(state)
            && let Some(check) =
                check_installed_agent_path("tick-agent", &path, home, worktree, plist_path)?
        {
            checks.push(check);
        }
    } else if cfg!(target_os = "linux") {
        let configured = provenant_config::tick_service_path(state);
        let default = home.join(".config/systemd/user/provenant-tick.service");
        for path in [configured, Some(default)].into_iter().flatten() {
            if checks.iter().any(|check| check.source == "tick-service") {
                break;
            }
            if let Some(check) =
                check_installed_agent_path("tick-service", &path, home, worktree, systemd_path)?
            {
                checks.push(check);
            }
        }
    }
    Ok(checks)
}
/// A lane's HOME and PROVENANT_STATE_DIR name the lane's own stores. An
/// installed release tree names the host state root that owns the receipt.
fn install_roots(
    roots: &provenant_core::Roots,
    assets: &Path,
) -> Result<provenant_core::Roots, Error> {
    let is_release = assets
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| provenant_records::SourceDigest::parse(name).is_ok())
        && assets
            .parent()
            .is_some_and(|parent| parent.file_name() == Some(std::ffi::OsStr::new("releases")));
    if is_release && let Some(state) = assets.parent().and_then(Path::parent) {
        return Ok(roots::state_candidate(roots, state.to_path_buf())?);
    }
    Ok(roots.clone())
}
/// Build-port findings rendered by `check config`: the effective `build.target`
/// layout with its source layer, and a warning when a warm slot's toolchain no
/// longer matches the repository pin.
fn build_port_findings(
    home: &Path,
    state: &Path,
    project: &Path,
) -> Result<Vec<Finding>, CheckError> {
    let relative = |path: &str| {
        let parsed = provenant_core::RelativePath::parse(path)
            .map_err(provenant_records::PathWireError::from)?;
        PathWire::from_relative(&parsed).map_err(CheckError::from)
    };
    let mut findings = Vec::new();
    let config_path = relative("config.toml")?;
    let Ok(ports) = PortTable::read_for(Some(project), state) else {
        return Ok(findings);
    };
    let layout = ports.build.target_layout();
    // The default needs no note: `config show` already reports its layer. A
    // layered override does, so `check` names the source that changed keying.
    if layout.source != Layer::Default {
        let components: Vec<&str> = layout.value.iter().map(|key| key.as_str()).collect();
        let description = if components.is_empty() {
            "a single shared directory".to_owned()
        } else {
            components.join(", ")
        };
        findings.push(Finding {
            rule: "build.target.source".into(),
            path: config_path,
            line: 1,
            message: format!(
                "build.target keys the warm Cargo target by {description} (source: {})",
                provenant_config::port_source_layer(layout.source)
            ),
        });
    }
    let Some(pin) = provenant_run::build::rust::pinned_toolchain(project) else {
        return Ok(findings);
    };
    let key = provenant_config::project_key_for(project)
        .unwrap_or_else(|| provenant_config::project_key(project));
    let root = provenant_run::build::paths::project_slots(home, &key);
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(findings);
    };
    for entry in entries.flatten() {
        let path = entry.path().join("slot.json");
        let Ok(Some(record)) = provenant_run::build::slots::SlotRecord::read(&path) else {
            continue;
        };
        if let Some((pin, warm)) =
            provenant_run::build::rust::toolchain_drift(&pin, record.warm_toolchain.as_deref())
        {
            let label = format!(
                "Library/Caches/provenant-slots/{key}/{}/slot.json",
                record.index
            );
            findings.push(Finding {
                rule: "build.toolchain_drift".into(),
                path: relative(&label)?,
                line: 1,
                message: format!(
                    "warm build cache uses rustc {warm} but the repository pins {pin}; the pinned build starts cold until its own target is warm"
                ),
            });
        }
    }
    Ok(findings)
}

pub fn run(
    check: Check,
    globals: &Globals,
    workers: &'static dyn provenant_confinement::worktrees::WorkerObserver,
) -> u8 {
    let (name, check) = match check {
        Check::Providers(args) => return crate::check_providers::run(args, globals, workers),
        Check::Config(page) => ("check config", Inspectable::Config(page)),
        Check::Install { source, page } => ("check install", Inspectable::Install { source, page }),
        Check::Release { base, head, page } => {
            ("check release", Inspectable::Release { base, head, page })
        }
        Check::Writing { paths, rules, page } => {
            ("check writing", Inspectable::Writing { paths, rules, page })
        }
    };
    run_inspection(name, check, globals)
}

pub fn config(page: provenant_cli::Page, globals: &Globals) -> u8 {
    run_inspection("config check", Inspectable::Config(page), globals)
}

fn run_inspection(name: &str, check: Inspectable, globals: &Globals) -> u8 {
    let result = inspect(check, globals);
    match result {
        Ok(page) => match page.human() {
            Ok(human) => emit(
                &CommandResult::new(name, page.outcome(), page),
                globals,
                &human,
                true,
            ),
            Err(_) => fail(
                name,
                Outcome::Error,
                "ENCODE",
                "cannot encode check findings",
                provenant_records::command_result::NextStep::condition(
                    "rerun the check with `--json` and report the encoding failure if it persists",
                ),
                globals,
            ),
        },
        Err(Error::Install(error)) => crate::install::install_error(name, &error, globals),
        Err(error) => fail(
            name,
            error.outcome(),
            if error.outcome() == Outcome::Invalid {
                "INVALID"
            } else {
                "EVIDENCE"
            },
            &error.to_string(),
            provenant_records::command_result::NextStep::condition(
                "correct the reported evidence or config condition and rerun the check",
            ),
            globals,
        ),
    }
}
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Inspection {
    Check(CheckPage),
    Writing {
        #[serde(flatten)]
        page: CheckPage<provenant_workflow::writing::FileFinding>,
        blockers: usize,
    },
}
impl Inspection {
    fn outcome(&self) -> Outcome {
        match self {
            Self::Check(p) => p.outcome(),
            Self::Writing { page, .. } => page.outcome(),
        }
    }
    fn human(&self) -> Result<String, serde_json::Error> {
        match self {
            Self::Check(p) => p.human(),
            Self::Writing { page: p, blockers } => {
                let mut text = String::new();
                for row in &p.findings {
                    let f = &row.finding;
                    text.push_str(&format!(
                        "{}:{}:{}: {:?}: {}: {}\n",
                        serde_json::to_string(&row.path)?,
                        f.line,
                        f.column,
                        f.severity,
                        f.rule,
                        f.message
                    ));
                }
                text.push_str(&format!("{} finding(s), {blockers} blocker(s)\n", p.count));
                if let Some(cursor) = &p.next_cursor {
                    text.push_str(&format!("next cursor: {cursor}\n"));
                }
                Ok(text)
            }
        }
    }
}
/// Advisory: attempt scratch above the configured share of free space. A
/// bounded, read-only census; an incomplete observation never claims safety or
/// danger it did not measure.
fn warn_on_attempt_scratch(roots: &provenant_core::Roots) {
    let Ok(config) = provenant_cli::config_reads::show_for(roots, "check config") else {
        return;
    };
    let share = config.gc.scratch_warning_share_value();
    if share <= 0.0 {
        return;
    }
    let scratch = roots.state.as_path().join(provenant_run::ATTEMPT_SCRATCH);
    let mut census = provenant_os::disk::DiskReport::with_walk_budget(
        scratch.clone(),
        0,
        10_000,
        Duration::from_millis(500),
    )
    .with_cancellation(CancelToken::new());
    // The whole census is summed below, so the measured entry's index is not
    // needed; discard the `#[must_use]` observation explicitly.
    let _ = census.measure("attempt_scratch", &scratch);
    let bytes = census.entries.iter().fold(0_u64, |sum, entry| {
        sum.saturating_add(entry.allocated_bytes)
    });
    let Ok(free) = provenant_confinement::disk::available_bytes_at_existing(roots.state.as_path())
    else {
        return;
    };
    if scratch_exceeds_share(bytes, free, share) {
        warn(
            Warning::new(
                provenant_records::warning::ATTEMPT_SCRATCH_HIGH,
                format!(
                    "attempt scratch holds {bytes} bytes with {free} bytes free, above gc.scratch_warning_share={share}; run `provenant gc --apply` to reclaim settled scratch"
                ),
                provenant_records::warning::detected_source(provenant_records::warning::ATTEMPT_SCRATCH_HIGH),
            )
            .subject(scratch.display().to_string()),
        );
    }
}

fn scratch_exceeds_share(bytes: u64, free: u64, share: f64) -> bool {
    (bytes as f64) > (free as f64) * share
}

fn inspect(check: Inspectable, globals: &Globals) -> Result<Inspection, Error> {
    let workspace = if matches!(check, Inspectable::Release { .. }) {
        roots::Workspace::Checkout
    } else {
        roots::Workspace::Project
    };
    let roots::Resolved {
        assets,
        home,
        project,
        roots,
        ..
    } = roots::resolve(globals, workspace, roots::Product::Required)?;
    warn_on_attempt_scratch(&roots);
    let selector = (
        env!("PROVENANT_SOURCE_DIGEST"),
        assets.as_os_str().as_encoded_bytes(),
        roots.state.as_path().as_os_str().as_encoded_bytes(),
        project.as_os_str().as_encoded_bytes(),
    );
    if let Inspectable::Writing { paths, rules, page } = check {
        use provenant_workflow::writing::{self, RuleSet};
        let set = match rules {
            provenant_cli::Rules::General => RuleSet::General,
            provenant_cli::Rules::Academic => RuleSet::Academic,
            provenant_cli::Rules::Legal => RuleSet::Legal,
        };
        let inspection = writing::inspect(&assets, &project, &paths, set)?;
        let evidence = inspection
            .evidence
            .iter()
            .map(|(p, b)| {
                (
                    p.to_string_lossy().into_owned(),
                    provenant_records::CanonicalV1::file_digest(b),
                )
            })
            .collect();
        let blockers = inspection
            .findings
            .iter()
            .filter(|f| f.finding.severity == writing::Severity::Blocker)
            .count();
        return Ok(Inspection::Writing {
            blockers,
            page: provenant_cli::check::findings_page(
                inspection.findings,
                evidence,
                ("writing", set.name(), selector),
                &page,
            )?,
        });
    }
    let page = match check {
        Inspectable::Writing { .. } => return Err(CheckError::Invalid("writing selector").into()),
        Inspectable::Config(page) => {
            let mut inspection =
                provenant_config::inspect_config(&roots, &provenant_cli::domains::SECTIONS)?;
            let build_findings = build_port_findings(&home, roots.state.as_path(), &project)?;
            inspection.check.count += build_findings.len();
            inspection.check.findings.extend(build_findings);
            if let Ok(config) = provenant_cli::config_reads::show_for(&roots, "check config") {
                for message in
                    provenant_cli::accounts::directory_findings(&config.domains.accounts, &home)
                {
                    inspection.check.findings.push(provenant_records::Finding {
                        rule: "config.accounts.directory".into(),
                        path: provenant_records::PathWire::from_relative(
                            &provenant_core::RelativePath::parse("config.toml")
                                .map_err(provenant_records::PathWireError::from)
                                .map_err(CheckError::from)?,
                        )
                        .map_err(CheckError::from)?,
                        line: 1,
                        message,
                    });
                }
            }
            for message in crate::pool_effort_warnings(&roots) {
                warn(Warning::new(
                    provenant_records::warning::POOL_EFFORT_UNSUPPORTED,
                    message,
                    provenant_records::warning::detected_source(
                        provenant_records::warning::POOL_EFFORT_UNSUPPORTED,
                    ),
                ));
            }
            for message in
                provenant_config::port_declaration_warnings(Some(&project), roots.state.as_path())
            {
                warn(Warning::new(
                    provenant_records::warning::PORT_DECLARATION_IGNORED,
                    message,
                    provenant_records::warning::detected_source(
                        provenant_records::warning::PORT_DECLARATION_IGNORED,
                    ),
                ));
            }
            Ok(provenant_cli::check::config_page(
                inspection,
                ("config", selector),
                &page,
            )?)
        }
        Inspectable::Install { source, page } => private_home(|private| {
            let install_roots = install_roots(&roots, &assets)?;
            let smoke = crate::release_smoke::SystemSmoke::new(Some(private))?;
            let cancel = CancelToken::new();
            let release = source
                .as_deref()
                .map(|path| {
                    // Resolve aliased ancestors (macOS /tmp, /var) as install does; the
                    // release tree itself still refuses symlinks.
                    let path = provenant_core::PathResolver::resolve_existing_ancestor(
                        &provenant_os::fs::SystemPathResolver,
                        path,
                    )
                    .unwrap_or_else(|_| path.to_path_buf());
                    Release::read(&path, env!("PROVENANT_TARGET_TRIPLE"))
                })
                .transpose()?;
            // Install inspection has no project binding. When a receipt exists
            // its recorded roots replace every path derived from the caller's
            // home; without one the caller's home only supplies the fallback
            // that lets `inspect_install` report `missing_receipt`.
            let policy = std::sync::Arc::new(provenant_config::policy::read(
                install_roots.state.as_path(),
                "",
                &Default::default(),
            ));
            let mut targets = match Targets::for_receipt(install_roots.clone(), policy.clone()) {
                Ok(Some(targets)) => targets,
                Ok(None) | Err(_) => Targets::new(install_roots.clone(), &home, &[], policy),
            };
            // A configuration defect is `check config`'s finding. It must not
            // stop this check, which then has no registered accounts to compare.
            if let Ok(config) =
                provenant_cli::config_reads::read_for(&install_roots, "check install")
            {
                targets.accounts = provenant_cli::accounts::homes(&config.domains.accounts);
                targets.hook_timeout_secs = config.domains.hooks.timeout_secs;
                targets.shared_settings =
                    crate::install::shared_settings(&config.domains.accounts, &targets.home)
                        .ok()
                        .flatten();
            }
            let inspection = provenant_config::inspect_install(
                &targets,
                release.as_ref(),
                env!("PROVENANT_TARGET_TRIPLE"),
                &smoke,
                &cancel,
            )?;
            let agent_checks = installed_agent_toolchain_checks(
                &targets.home,
                &project,
                install_roots.state.as_path(),
            )?;
            let context = provenant_cli::check::CheckContext::new(
                &targets.home,
                install_roots.state.as_path(),
            );
            let result = provenant_cli::check::install_page(
                inspection,
                &context,
                &targets.accounts,
                (
                    "install",
                    &source.as_ref().map(|p| p.as_os_str().as_encoded_bytes()),
                    selector,
                    &agent_checks,
                ),
                &page,
            )?;
            for message in agent_checks.iter().filter_map(|check| {
                check.warning.map(|reason| {
                    format!(
                        "{} PATH would make trusted_lane_toolchain fall back ({reason}); ensure the trusted rustup shim is on PATH when reinstalling the agent",
                        check.source
                    )
                })
            }) {
                warn(Warning::new(
                    provenant_records::warning::AGENT_TOOLCHAIN_PATH,
                    message,
                 provenant_records::warning::detected_source(provenant_records::warning::AGENT_TOOLCHAIN_PATH)));
            }
            let apps = crate::apps::dir(&targets.home);
            let login_item = crate::apps::stale_login_item(&apps);
            if login_item.exists() {
                // An app without the Contents/MacOS helper still launches the
                // menu bar through the nested bundle: removing it by hand would
                // leave no menu bar, so only the upgrade path is safe there.
                let helper = crate::apps::app_path(&apps).join("Contents/MacOS/quota-menubar");
                let message = if helper.is_file() {
                    format!(
                        "the old menu login item is still installed at {}; run `provenant upgrade` to remove its registration, or delete the bundle and bootout its `application.dev.provenant.menu.*` launchd label manually, so only the LaunchAgent starts the menu bar",
                        login_item.display()
                    )
                } else {
                    format!(
                        "the installed app predates the menu bar helper and still launches it from the old login item at {}; run `provenant upgrade` to install the current app, which then removes the login item",
                        login_item.display()
                    )
                };
                warn(Warning::new(
                    provenant_records::warning::STALE_LOGIN_ITEM_ADVISORY,
                    message,
                    provenant_records::warning::detected_source(
                        provenant_records::warning::STALE_LOGIN_ITEM_ADVISORY,
                    ),
                ));
            }
            Ok(result)
        }),
        Inspectable::Release { base, head, page } => {
            git_page(&project, roots.state.as_path(), |git| {
                let range = match base.zip(head) {
                    Some((base, head)) => Some((
                        provenant_cli::check::resolve_revision(git, &base)?,
                        provenant_cli::check::resolve_revision(git, &head)?,
                    )),
                    None => None,
                };
                let selector = (
                    "release",
                    range.map(|(a, b)| (a.to_string(), b.to_string())),
                    selector,
                );
                let ports = PortTable::read_for(Some(&project), roots.state.as_path())?;
                provenant_config::dispatch_port_backend(
                    &ports.release.backend,
                    || {
                        Ok(provenant_cli::check::release_page(
                            git, range, &selector, &page,
                        )?)
                    },
                    |command| {
                        command_release_page(
                            &project,
                            roots.state.as_path(),
                            command.clone(),
                            ports.release.source,
                            range,
                            &selector,
                            &page,
                        )
                    },
                    || Err(ReleasePortFailure::Disabled.into()),
                )
            })
        }
    }?;
    Ok(Inspection::Check(page))
}
fn command_release_page(
    project: &Path,
    state: &Path,
    command: provenant_config::PortCommand,
    source: Layer,
    range: Option<(provenant_core::GitOid, provenant_core::GitOid)>,
    selector: impl serde::Serialize,
    page: &provenant_cli::Page,
) -> Result<CheckPage, Error> {
    let executor = SystemExecutor::new(1).map_err(|_| ReleasePortFailure::Executor)?;
    let mut arguments = Vec::new();
    if let Some((base, head)) = range {
        arguments.push(std::ffi::OsString::from("--base"));
        arguments.push(std::ffi::OsString::from(base.to_string()));
        arguments.push(std::ffi::OsString::from("--head"));
        arguments.push(std::ffi::OsString::from(head.to_string()));
    }
    let cancel = CancelToken::new();
    let mut execution = provenant_config::execute_port_command(
        &executor,
        &command,
        project,
        &arguments,
        &[],
        Duration::from_secs(60),
        &cancel,
    );
    let output = (|| {
        let outcome = execution
            .outcome
            .as_ref()
            .ok_or_else(|| ReleasePortFailure::Command(disposition_name(execution.disposition)))?;
        if execution.disposition != PortCommandDisposition::Succeeded {
            return Err(ReleasePortFailure::Command(disposition_name(
                execution.disposition,
            )));
        }
        if !execution.capture_complete() {
            return Err(ReleasePortFailure::Incomplete);
        }
        let output: ReleaseCommandOutput = serde_json::from_slice(&outcome.stdout.bytes)
            .map_err(|_| ReleasePortFailure::InvalidOutput)?;
        if output.findings.iter().any(|finding| finding.line == 0) {
            return Err(ReleasePortFailure::InvalidOutput);
        }
        Ok(output)
    })();
    if output.is_err() && execution.disposition == PortCommandDisposition::Succeeded {
        execution.disposition = PortCommandDisposition::Unknown;
    }
    let range_key = range.map_or_else(
        || "working-tree".to_owned(),
        |(base, head)| format!("{base}:{head}"),
    );
    let key = format!(
        "{}:{range_key}",
        CanonicalV1::file_digest(project.as_os_str().as_encoded_bytes())
    );
    match provenant_config::record_port_command(
        state,
        "release",
        source,
        "check",
        &key,
        &execution,
        provenant_config::PortReceiptLifetime::AgeDays {
            days: provenant_config::DEFAULT_PORT_COMMAND_RECEIPT_AGE_DAYS,
        },
    ) {
        Ok(provenant_config::PortCommandPublication::Durable) => {}
        Ok(provenant_config::PortCommandPublication::VisibleDurabilityUnconfirmed { cause }) => {
            return Err(ReleasePortFailure::EvidenceVisible(cause).into());
        }
        Err(_) => return Err(ReleasePortFailure::Evidence.into()),
    }
    let output: ReleaseCommandOutput = output?;
    let normalized =
        serde_json::to_vec(&output.findings).map_err(|_| ReleasePortFailure::InvalidOutput)?;
    let findings_digest = CanonicalV1::file_digest(&normalized);
    let findings = output
        .findings
        .into_iter()
        .map(|finding| Finding {
            rule: finding.rule,
            path: finding.path,
            line: finding.line,
            message: finding.message,
        })
        .collect();
    let evidence = vec![("release-command-findings".to_owned(), findings_digest)];
    Ok(provenant_cli::check::findings_page(
        findings, evidence, selector, page,
    )?)
}

fn disposition_name(disposition: PortCommandDisposition) -> &'static str {
    match disposition {
        PortCommandDisposition::Succeeded => "succeeded",
        PortCommandDisposition::Unknown => "unknown",
        PortCommandDisposition::Refused => "refused",
        PortCommandDisposition::TimedOut => "timed_out",
        PortCommandDisposition::Cancelled => "cancelled",
        PortCommandDisposition::Failed => "failed",
    }
}

fn private_home<T>(operation: impl FnOnce(&Path) -> Result<T, Error>) -> Result<T, Error> {
    let temp = fs::canonicalize(&std::env::temp_dir()).map_err(io::Error::from)?;
    let anchor = provenant_os::fs::Directory::open_anchor(&temp)?;
    let name = provenant_os::fs::temporary_name()?;
    anchor.mkdir(&name, 0o700)?;
    let result = operation(&temp.join(&name));
    let cleanup = anchor.rmdir(&name);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(value), Err(error)) => {
            provenant_records::warning::warn(
                provenant_records::warning::Warning::new(
                    provenant_records::warning::PRIVATE_CHECK_DIR_UNCLEAN,
                    format!("cannot clean private check directory: {error}"),
                    provenant_records::warning::detected_source(
                        provenant_records::warning::PRIVATE_CHECK_DIR_UNCLEAN,
                    ),
                )
                .once_per_change(),
            );
            Ok(value)
        }
        (Ok(value), Ok(())) => Ok(value),
    }
}
fn git_page(
    project: &Path,
    host_state: &Path,
    operation: impl FnOnce(&GitContext<'_>) -> Result<CheckPage, Error>,
) -> Result<CheckPage, Error> {
    private_home(|home| {
        let git = provenant_os::git::git_executable()
            .ok_or(CheckError::Evidence("Git executable unavailable"))?;
        let git = fs::canonicalize(&git)?;
        let runtime = provenant_confinement::UtilityRuntime::new(git, home, host_state)?;
        let executor = SystemExecutor::new(1)?;
        let cancel = CancelToken::new();
        let repo = runtime.open_read_repo(
            &executor,
            project,
            provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
            &cancel,
        )?;
        operation(&GitContext {
            host_state,
            repo: &repo,
            runtime: &runtime,
            executor: &executor,
            cancel: &cancel,
        })
    })
}

#[cfg(test)]
mod scratch_warning_tests {
    #[test]
    fn small_positive_shares_keep_their_threshold() {
        assert!(!super::scratch_exceeds_share(
            99,
            1_000_000_000,
            0.000_000_1
        ));
        assert!(super::scratch_exceeds_share(
            101,
            1_000_000_000,
            0.000_000_1
        ));
    }
}
