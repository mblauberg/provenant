//! Quota arguments, composition through OS crate's safe filesystem, and render.
#[path = "quota_deferred.rs"]
mod deferred;
#[path = "quota_notice.rs"]
mod notice;
use crate::metadata::CatalogueArg;
use clap::{Args, Subcommand, ValueEnum};
use provenant_core::{Clock, Roots};
use provenant_os::{
    clock::SystemClock,
    fs::{Directory, FsError, LockMode, Publication, PublishMode},
};
use provenant_quota::{
    schedule::{self, Detection, QuotaQuery, QuotaTick},
    *,
};
use provenant_records::warning::{LIVE_RECORD_FORMAT_CHANGED, Warning, warn};
use provenant_records::{CommandError, CommandResult, Outcome};
use std::{
    ffi::OsStr,
    io::{self, Read},
    path::{Path, PathBuf},
};
use thiserror::Error;

#[derive(Clone, Debug, Args)]
pub struct Filter {
    /// Restrict to this adapter
    #[arg(long)]
    pub adapter: Option<String>,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Trigger {
    Timer,
    Panel,
    Manual,
    Wake,
    Power,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DisplayHeadline {
    Auto,
    #[value(name = "5h")]
    FiveHour,
    Weekly,
}
impl From<DisplayHeadline> for Headline {
    fn from(value: DisplayHeadline) -> Self {
        match value {
            DisplayHeadline::Auto => Self::Auto,
            DisplayHeadline::FiveHour => Self::FiveHour,
            DisplayHeadline::Weekly => Self::Weekly,
        }
    }
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Power {
    Ac,
    Battery,
    Low,
}
#[derive(Clone, Debug, Subcommand)]
pub enum Quota {
    /// Show recorded provider quota
    Show(Filter),
    /// List recorded quota readings with resets, plan changes and the plan price in force
    ///
    /// Readings are kept by `quota tick` and refreshes, one per distinct
    /// reading, oldest first. `--since` and `--until` take seconds ago, a date
    /// or an RFC3339 timestamp. Without `--limit` the newest 50 readings are kept.
    History {
        /// Account label or key
        #[arg(long)]
        account: Option<String>,
        /// Earliest reading
        #[arg(long, value_parser = crate::grammar::since)]
        since: Option<jiff::Timestamp>,
        /// Latest reading
        #[arg(long, value_parser = crate::grammar::since)]
        until: Option<jiff::Timestamp>,
        /// Most readings to return
        #[arg(long, default_value_t = 50, catalog_u32_range = 1..=100_000)]
        limit: u32,
    },
    /// Remove recorded provider refusals and report what was cleared
    ///
    /// ACCOUNT is an account label or key. With MODEL, only refusals for that
    /// model are removed; without it every recorded refusal for the account is
    /// removed. Each clearing is recorded with source `manual`.
    Clear {
        /// Account label or key
        account: String,
        /// Model whose refusals to clear (adapter prefix optional)
        model: Option<String>,
    },
    /// Set menu bar display choices, then show quota
    ///
    /// With no options nothing changes. `--icon` takes `most_constrained` or an
    /// account entry id or unique label, and stores the entry id.
    Display {
        /// Window the menu bar leads with
        #[arg(long, value_enum)]
        headline: Option<DisplayHeadline>,
        /// Account the menu bar icon follows, or `most_constrained`
        #[arg(long)]
        icon: Option<String>,
    },
    /// Refresh quota and record a pacing tick
    Tick {
        #[command(flatten)]
        adapter: Filter,
        /// What caused this tick
        #[arg(long, value_enum, default_value = "manual")]
        trigger: Trigger,
        /// Current power state
        #[arg(long, value_enum, default_value = "ac")]
        power: Power,
    },
}
impl From<Trigger> for schedule::Trigger {
    fn from(value: Trigger) -> Self {
        match value {
            Trigger::Timer => Self::Timer,
            Trigger::Panel => Self::Panel,
            Trigger::Manual => Self::Manual,
            Trigger::Wake => Self::Wake,
            Trigger::Power => Self::Power,
        }
    }
}
impl From<Power> for schedule::Power {
    fn from(value: Power) -> Self {
        match value {
            Power::Ac => Self::Ac,
            Power::Battery => Self::Battery,
            Power::Low => Self::Low,
        }
    }
}
#[derive(Debug, Error)]
pub(crate) enum EdgeError {
    #[error(transparent)]
    Usage(#[from] provenant_telemetry::usage::UsageError),
    #[error(transparent)]
    Telemetry(#[from] provenant_telemetry::TelemetryError),
    #[error(transparent)]
    Run(#[from] provenant_run::RunError),
    #[error(transparent)]
    Quota(#[from] QuotaError),
    #[error(transparent)]
    Config(#[from] provenant_config::ConfigError),
    #[error(transparent)]
    Fs(#[from] FsError),
    #[error("cannot encode quota record")]
    Encode(#[from] serde_json::Error),
    #[error("cannot read quota record at {path:?}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("quota state requires private owned directories")]
    Permissions,
    #[error("quota time is out of range")]
    Time,
    #[error("invalid quota adapter")]
    Adapter,
    #[error("quota report exceeds 1 MiB; filter with --adapter")]
    TooLarge,
    #[error(
        "quota history report exceeds 16 MiB; filter with --account, --since or --until, or lower --limit"
    )]
    HistoryTooLarge,
    #[error("{0}")]
    Display(String),
    #[error("{0}")]
    MonthlyPacing(String),
    #[error("quota report path is not UTF-8")]
    Path,
}
fn durable(publication: Publication) -> Result<(), EdgeError> {
    Ok(publication.require_durable()?)
}
fn create_path(path: &Path) -> Result<Directory, EdgeError> {
    let dir = match Directory::open_anchor(path) {
        Ok(dir) => dir,
        Err(error) if error.is_not_found() => {
            let parent = Directory::open_anchor(path.parent().ok_or(EdgeError::Permissions)?)?;
            let name = path.file_name().ok_or(EdgeError::Permissions)?;
            match parent.mkdir(name, 0o700) {
                Ok(()) => parent.sync()?,
                Err(e) if e.is_exists() => {}
                Err(e) => return Err(e.into()),
            }
            parent.open_verified_directory(name)?
        }
        Err(error) => return Err(error.into()),
    };
    Ok(dir)
}
pub(crate) fn private(path: &Path) -> Result<Directory, EdgeError> {
    let dir = create_path(path)?;
    let meta = dir.metadata()?;
    if meta.mode & 0o077 != 0 || meta.uid != provenant_os::fs::effective_uid() {
        return Err(EdgeError::Permissions);
    }
    Ok(dir)
}
pub(crate) fn child(parent: &Directory, name: &OsStr) -> Result<Directory, EdgeError> {
    match parent.mkdir(name, 0o700) {
        Ok(()) => parent.sync()?,
        Err(e) if e.is_exists() => {}
        Err(e) => return Err(e.into()),
    }
    let dir = parent.open_verified_directory(name)?;
    let meta = dir.metadata()?;
    if meta.mode & 0o077 != 0 || meta.uid != provenant_os::fs::effective_uid() {
        return Err(EdgeError::Permissions);
    }
    Ok(dir)
}
fn check_private(dir: &Directory) -> Result<(), EdgeError> {
    let meta = dir.metadata()?;
    if meta.mode & 0o777 != 0o700 || meta.uid != provenant_os::fs::effective_uid() {
        return Err(EdgeError::Permissions);
    }
    Ok(())
}
fn read_records(dir: &Directory) -> Result<Vec<AccountRecord>, EdgeError> {
    check_private(dir)?;
    let mut records = Vec::new();
    for entry in dir.entries()? {
        let entry = entry?;
        if entry == "report.json"
            || entry == "quota.lock"
            || entry == crate::quota_history::DIRECTORY
            || entry.to_str().is_some_and(|s| s.starts_with('.'))
        {
            continue;
        }
        let Some(key) = entry.to_str().filter(|s| component(s)) else {
            return Err(QuotaError::Invalid("account directory").into());
        };
        let account_dir = dir.open_verified_directory(&entry)?;
        check_private(&account_dir)?;
        for file in account_dir.entries()? {
            let file = file?;
            if file.to_str().is_some_and(|s| s.starts_with('.')) {
                continue;
            }
            let name = file
                .to_str()
                .and_then(|s| s.strip_suffix(".json"))
                .filter(|s| component(s))
                .ok_or(QuotaError::Invalid("snapshot path"))?;
            let mut bytes = Vec::new();
            let reader = account_dir.open_read(&file)?;
            let meta = reader.metadata()?;
            if meta.mode & 0o777 != 0o600 || meta.uid != provenant_os::fs::effective_uid() {
                return Err(EdgeError::Permissions);
            }
            reader
                .take(MAX_RECORD_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|source| EdgeError::Read {
                    path: PathBuf::from(key).join(&file),
                    source,
                })?;
            let record = AccountRecord::decode(&bytes)?;
            if record.account.adapter != name || record.account.account_key != key {
                return Err(QuotaError::Invalid("snapshot path identity").into());
            }
            records.push(record);
            if records.len() > MAX_ACCOUNTS {
                return Err(QuotaError::Invalid("account bound").into());
            }
        }
    }
    deferred::overlay(dir, &mut records)?;
    records.sort_by(|a, b| {
        (&a.account.adapter, &a.account.account_key)
            .cmp(&(&b.account.adapter, &b.account.account_key))
    });
    Ok(records)
}

/// Quota publications are short. If another writer is publishing, leave this
/// observation for the next refresh instead of waiting on the quota ledger.
fn try_quota_lock(dir: &Directory) -> Result<Option<provenant_os::fs::LockGuard>, EdgeError> {
    match dir.try_lock(OsStr::new("quota.lock"), LockMode::Exclusive) {
        Ok(lock) => Ok(Some(lock)),
        Err(FsError::LockTimeout { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Read validated quota state without creating directories or refreshing providers.
pub(crate) fn read_cache(roots: &Roots) -> Result<Vec<AccountRecord>, EdgeError> {
    read_cache_at(roots.state.as_path())
}

pub(crate) fn read_cache_at(state: &Path) -> Result<Vec<AccountRecord>, EdgeError> {
    let root = match Directory::open_anchor(state) {
        Ok(root) => root,
        Err(error) if error.is_not_found() => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let directory = match root.open_verified_directory(OsStr::new("quota")) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    check_private(&root)?;
    read_records(&directory)
}

/// Recheck monthly spend; lock contention is advisory, with durable deferred debt.
pub(crate) fn reserve_allowance_launch(
    roots: &Roots,
    route: &provenant_records::ResolvedRoute,
    launch_id: &str,
    config: &provenant_routing::RoutingConfig,
    catalogue: &provenant_routing::Catalogue,
    policies: &[QuotaPolicy],
    now: provenant_core::WallTime,
) -> Result<Option<String>, EdgeError> {
    let Some(key) = &route.account_key else {
        return Ok(None);
    };
    let model = provenant_routing::ModelId::parse(&format!("{}/{}", route.adapter, route.model))
        .map_err(|e| EdgeError::Display(e.to_string()))?;
    let ttl = schedule::interval(
        policies,
        &route.adapter,
        schedule::Trigger::Timer,
        schedule::Power::Ac,
    )
    .and_then(|ttl| i64::try_from(ttl).ok())
    .unwrap_or(0);
    let assess = |record: Option<&AccountRecord>| {
        let observation =
            record.map(|r| provenant_routing::QuotaObservation::from_record(model.clone(), r, ttl));
        provenant_routing::monthly_allowance_assessment(
            catalogue,
            config,
            now,
            &model,
            Some(key),
            observation.as_ref(),
        )
    };
    if assess(None).is_some_and(|a| !a.active) {
        return Ok(None);
    }
    let records = read_cache(roots)?;
    let current = records
        .iter()
        .find(|r| r.account.adapter == route.adapter && r.account.account_key == *key);
    let Some(assessment) = assess(current).filter(|a| a.active) else {
        return Ok(None);
    };
    if current.is_some_and(|r| r.allowance.contains_launch(launch_id)) {
        return Ok(None);
    }
    if assessment.constrained {
        return Err(EdgeError::MonthlyPacing(assessment.detail));
    }
    let scope = AccountScope {
        extra: Default::default(),
        adapter: route.adapter.clone(),
        account_key: key.clone(),
        label: key.clone(),
    };
    scope.validate()?;
    let root = private(roots.state.as_path())?;
    let directory = child(&root, OsStr::new("quota"))?;
    let clock = SystemClock::new();
    let lock = directory.lock(
        OsStr::new("quota.lock"),
        LockMode::Exclusive,
        provenant_core::WaitBudget::up_to(
            clock.mono_now(),
            provenant_core::DurationMicros::from_micros(50_000),
        ),
        &provenant_core::CancelToken::new(),
        &clock,
    );
    let _lock = match lock {
        Ok(lock) => lock,
        Err(FsError::LockTimeout { .. }) => {
            deferred::record(
                &directory,
                &scope,
                launch_id,
                now.unix_seconds(),
                assessment
                    .windows
                    .iter()
                    .map(|w| w.cost_basis_points)
                    .max()
                    .unwrap_or(assessment.initial_launch_cost_basis_points),
            )?;
            return Ok(Some("monthly allowance ledger busy; admitted with deferred reservation for next publication".into()));
        }
        Err(error) => return Err(error.into()),
    };
    let mut records = read_records(&directory)?;
    let current = records
        .iter()
        .find(|r| r.account.adapter == scope.adapter && r.account.account_key == scope.account_key)
        .cloned();
    let mut next = current
        .clone()
        .unwrap_or_else(|| AccountRecord::empty(scope.clone()));
    if next.allowance.contains_launch(launch_id) {
        return Ok(None);
    }
    if let Some(snapshot) = &next.snapshot {
        next.allowance.observe(snapshot);
    }
    let Some(assessment) = assess(Some(&next)).filter(|a| a.active) else {
        return Ok(None);
    };
    if assessment.constrained {
        return Err(EdgeError::MonthlyPacing(assessment.detail));
    }
    next.allowance.record_launch(
        launch_id,
        now.unix_seconds(),
        assessment
            .windows
            .iter()
            .map(|w| w.cost_basis_points)
            .max()
            .unwrap_or(assessment.initial_launch_cost_basis_points),
    )?;
    next.revision = next
        .revision
        .checked_add(1)
        .ok_or(QuotaError::NumberOutOfRange)?;
    next.validate()?;
    write_intent(
        &directory,
        roots.state.as_path(),
        &UpdateIntent {
            account: scope,
            expected: current,
            replacement: Some(next),
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        },
        &mut records,
    )?;
    Ok(None)
}

pub(crate) fn persist_provider_refusal(
    state_root: &Path,
    route: &provenant_records::run::RouteRecord,
    pool: Option<&str>,
    now_unix_seconds: i64,
    resets_unix_seconds: Option<i64>,
) -> Result<(), EdgeError> {
    persist_provider_refusal_once(
        state_root,
        route,
        pool,
        now_unix_seconds,
        resets_unix_seconds,
        false,
    )
}

pub(crate) fn persist_provider_refusal_once(
    state_root: &Path,
    route: &provenant_records::run::RouteRecord,
    pool: Option<&str>,
    now_unix_seconds: i64,
    resets_unix_seconds: Option<i64>,
    replay: bool,
) -> Result<(), EdgeError> {
    let adapter = route
        .provider
        .as_deref()
        .ok_or(QuotaError::Invalid("provider refusal route"))?;
    let model = route
        .model
        .as_deref()
        .ok_or(QuotaError::Invalid("provider refusal route"))?;
    let account = AccountScope {
        extra: Default::default(),
        adapter: adapter.to_owned(),
        account_key: route
            .account_key
            .clone()
            .ok_or(QuotaError::Invalid("provider refusal account"))?,
        label: route
            .account_label
            .clone()
            .ok_or(QuotaError::Invalid("provider refusal account label"))?,
    };
    account.validate()?;

    let root = private(state_root)?;
    let directory = child(&root, OsStr::new("quota"))?;
    let Some(_lock) = try_quota_lock(&directory)? else {
        return Ok(());
    };
    let mut records = read_records(&directory)?;
    let current = records
        .iter()
        .find(|record| {
            record.account.adapter == account.adapter
                && record.account.account_key == account.account_key
        })
        .cloned();
    let local_model = model.strip_prefix(&format!("{adapter}/")).unwrap_or(model);
    let same_scope = |other_model: &str, other_pool: Option<&str>| match pool {
        Some(pool) => other_pool == Some(pool),
        None => other_pool.is_none() && other_model == local_model,
    };
    // Replayed settlement evidence must not undo a later observation or a
    // recorded clearing. A live refusal at the same second is new evidence.
    if current.as_ref().is_some_and(|record| {
        record.refusals.iter().any(|refusal| {
            same_scope(&refusal.model, refusal.pool.as_deref())
                && (refusal.observed_unix_seconds > now_unix_seconds
                    || (replay && refusal.observed_unix_seconds == now_unix_seconds))
        }) || (replay
            && record.cleared_refusals.iter().any(|clearing| {
                same_scope(&clearing.model, clearing.pool.as_deref())
                    && clearing.observed_unix_seconds >= now_unix_seconds
            }))
    }) {
        return Ok(());
    }
    let account = current.as_ref().map_or(&account, |record| &record.account);
    let intent = provenant_quota::record_refusal(
        current.as_ref(),
        account,
        model,
        pool,
        now_unix_seconds,
        resets_unix_seconds,
    )?;
    write_intent(&directory, state_root, &intent, &mut records)
}

/// Publish a pre-launch authentication failure through the quota/readiness owner.
/// Transport errors and boundary refusals are not authentication observations.
pub(crate) fn persist_preparation_login_failure(
    state: &Path,
    account: &AccountScope,
    reason: ReadinessReason,
    now: i64,
) -> Result<(), EdgeError> {
    let failure = match reason {
        ReadinessReason::SignedOut => ProbeFailure::Auth,
        ReadinessReason::LoginExpired => ProbeFailure::LoginExpired,
        _ => return Err(QuotaError::Invalid("preparation login failure").into()),
    };
    account.validate()?;
    let root = private(state)?;
    let directory = child(&root, OsStr::new("quota"))?;
    let Some(_lock) = try_quota_lock(&directory)? else {
        return Err(QuotaError::Conflict.into());
    };
    let mut records = read_records(&directory)?;
    let current = records
        .iter()
        .find(|r| {
            r.account.adapter == account.adapter && r.account.account_key == account.account_key
        })
        .cloned();
    if current
        .as_ref()
        .is_some_and(|r| r.successful_login_observed_at().is_some_and(|at| at > now))
    {
        return Ok(());
    }
    let mut next = current
        .clone()
        .unwrap_or_else(|| AccountRecord::empty(account.clone()));
    // Identity mismatch remains owned by an account-identifying login probe.
    let reason = if next.last_error == Some(ProbeFailure::AccountMismatch) {
        ReadinessReason::AccountMismatch
    } else {
        next.last_error = Some(failure);
        reason
    };
    next.auth_verified_unix_seconds = None;
    next.auth_state = None;
    next.last_attempt_unix_seconds = Some(now);
    next.revision = next
        .revision
        .checked_add(1)
        .ok_or(QuotaError::NumberOutOfRange)?;
    let intent = UpdateIntent {
        account: next.account.clone(),
        expected: current,
        replacement: Some(next),
        clear_provider_observations: false,
        readiness_probe_result: Some(Some(reason)),
        login_probe_expiry: None,
    };
    write_intent_at(&directory, state, &intent, &mut records, now)
}

pub(crate) fn persist_capacity_cooldown(
    state_root: &Path,
    route: &provenant_records::run::RouteRecord,
    now_unix_seconds: i64,
    duration_seconds: u64,
) -> Result<(), EdgeError> {
    if duration_seconds == 0 {
        return Ok(());
    }
    let adapter = route
        .provider
        .as_deref()
        .ok_or(QuotaError::Invalid("capacity cooldown route"))?;
    let model = route
        .model
        .as_deref()
        .ok_or(QuotaError::Invalid("capacity cooldown route"))?;
    let account = AccountScope {
        extra: Default::default(),
        adapter: adapter.to_owned(),
        account_key: route
            .account_key
            .clone()
            .ok_or(QuotaError::Invalid("capacity cooldown account"))?,
        label: route
            .account_label
            .clone()
            .ok_or(QuotaError::Invalid("capacity cooldown account label"))?,
    };
    account.validate()?;

    let root = private(state_root)?;
    let directory = child(&root, OsStr::new("quota"))?;
    let Some(_lock) = try_quota_lock(&directory)? else {
        return Ok(());
    };
    let mut records = read_records(&directory)?;
    let current = records
        .iter()
        .find(|record| {
            record.account.adapter == account.adapter
                && record.account.account_key == account.account_key
        })
        .cloned();
    let account = current.as_ref().map_or(&account, |record| &record.account);
    let Some(intent) = provenant_quota::record_capacity_cooldown(
        current.as_ref(),
        account,
        model,
        now_unix_seconds,
        duration_seconds,
    )?
    else {
        return Ok(());
    };
    write_intent(&directory, state_root, &intent, &mut records)
}

/// The adapter's registered free pool when a successful model draws on it.
/// Model classification comes from the catalogue and the pool name from the
/// adapter registry; neither is a literal here.
fn successful_free_pool(adapter: &str, model: &str) -> Option<String> {
    let id = provenant_routing::ModelId::parse(model).ok()?;
    let catalogue = provenant_routing::Catalogue::bundled().ok()?;
    provenant_routing::free_pools(adapter, || catalogue.is_free_model(&id))
        .into_iter()
        .next()
}

/// Record successful account-scoped provider evidence, without inventing quota.
pub(crate) fn persist_provider_success(
    state_root: &Path,
    route: &provenant_records::run::RouteRecord,
    now: i64,
) -> Result<(), EdgeError> {
    persist_success(state_root, route, now, false)
}

/// Only a current successful login observation may clear retained authentication readiness.
pub(crate) fn persist_login_probe_success(
    state_root: &Path,
    route: &provenant_records::run::RouteRecord,
    now: i64,
) -> Result<(), EdgeError> {
    persist_success(state_root, route, now, true)
}

fn persist_success(
    state_root: &Path,
    route: &provenant_records::run::RouteRecord,
    now: i64,
    login_probe: bool,
) -> Result<(), EdgeError> {
    let (Some(adapter), Some(key)) = (route.provider.as_deref(), route.account_key.as_deref())
    else {
        return Ok(());
    };
    let root = if login_probe {
        private(state_root)?
    } else {
        match Directory::open_anchor(state_root) {
            Ok(root) => root,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    };
    let directory = if login_probe {
        child(&root, OsStr::new("quota"))?
    } else {
        match root.open_verified_directory(OsStr::new("quota")) {
            Ok(dir) => dir,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    };
    check_private(&root)?;
    let Some(_lock) = try_quota_lock(&directory)? else {
        return Ok(());
    };
    let mut records = read_records(&directory)?;
    let current = records
        .iter()
        .find(|r| r.account.adapter == adapter && r.account.account_key == key)
        .cloned();
    // Reservation time is not failure evidence. Compare recovery against
    // the readiness owner's actual account-wide authentication observation.
    let newer_failure = if login_probe {
        recorded_readiness_file(state_root, adapter, key)?.is_some_and(|file| {
            file.records.iter().any(|record| {
                record.scope.host == LOCAL_HOST
                    && record.authentication_failure()
                    && record.observed_unix_seconds >= now
            })
        })
    } else {
        false
    };
    if newer_failure
        || (login_probe
            && current.as_ref().is_some_and(|record| {
                record
                    .successful_login_observed_at()
                    .is_some_and(|at| at > now)
            }))
    {
        return Ok(());
    }
    let mut next = match &current {
        Some(record) => record.clone(),
        None => {
            let Some(label) = route.account_label.as_ref() else {
                return Ok(());
            };
            let account = AccountScope {
                extra: Default::default(),
                adapter: adapter.into(),
                account_key: key.into(),
                label: label.clone(),
            };
            account.validate()?;
            AccountRecord::empty(account)
        }
    };
    // A lane launched before a mismatch is not evidence of the current
    // signed-in identity, and must not supersede the verifying probe.
    if next.last_error == Some(ProbeFailure::AccountMismatch)
        && !(login_probe
            && provenant_records::AdapterSpec::get(adapter)
                .is_some_and(|spec| spec.login.check_names_account))
    {
        return Ok(());
    }
    next.auth_verified_unix_seconds = Some(
        next.auth_verified_unix_seconds
            .map_or(now, |at| at.max(now)),
    );
    if login_probe {
        next.auth_state = Some(AuthState {
            extra: next
                .auth_state
                .as_ref()
                .map_or_else(Default::default, |auth| auth.extra.clone()),
            signed_in: Some(true),
            observed_unix_seconds: Some(now),
            ..Default::default()
        });
    }
    next.auth_retry_pending = false;
    // Supersede older probes, while preserving a probe reserved after this
    // login observation. A reservation is not a later authentication failure.
    let newer_probe = login_probe
        && next.claim.is_some()
        && next.last_attempt_unix_seconds.is_some_and(|at| at > now);
    if !newer_probe {
        next.claim = None;
    }
    if next.last_error.is_some_and(ProbeFailure::needs_login) {
        next.last_error = None;
        next.failures = 0;
        next.backoff_until_unix_seconds = None;
        if !newer_probe {
            next.last_attempt_unix_seconds = None;
        }
    }
    if next
        .snapshot
        .as_ref()
        .is_some_and(|s| s.status == QuotaStatus::AuthRequired)
    {
        next.snapshot = None;
    }
    // A completed run on this route is direct evidence the model still works:
    // clear its recorded refusal with source `run`. A login probe proves only
    // authentication, so it never clears a quota refusal.
    if !login_probe && let Some(model) = route.model.as_deref() {
        // A free-model launch proves the keyless pool, not just the one model
        // that happened to hit the 429, so clear the pool's refusal first and
        // name the observed success as its source.
        if let Some(pool) = successful_free_pool(adapter, model) {
            provenant_quota::clear_refusals(
                &mut next,
                now,
                RefusalClearSource::ObservedSuccess,
                |refusal| refusal.pool.as_deref() == Some(pool.as_str()),
            )?;
        }
        let prefix = format!("{adapter}/");
        let model = model.strip_prefix(&prefix).unwrap_or(model);
        provenant_quota::clear_refusals(&mut next, now, RefusalClearSource::Run, |refusal| {
            refusal.model == model && !refusal.account_wide()
        })?;
    }
    next.revision = next
        .revision
        .checked_add(1)
        .ok_or(QuotaError::NumberOutOfRange)?;
    let intent = UpdateIntent {
        account: next.account.clone(),
        expected: current,
        replacement: Some(next),
        clear_provider_observations: false,
        readiness_probe_result: login_probe.then_some(None),
        login_probe_expiry: None,
    };
    if login_probe {
        write_intent_at(&directory, state_root, &intent, &mut records, now)?;
    } else {
        write_intent(&directory, state_root, &intent, &mut records)?;
    }

    // Publish the changed row so an already-open menu receives the event.
    let mut bytes = Vec::new();
    let reader = match directory.open_read(OsStr::new("report.json")) {
        Ok(reader) => reader,
        Err(error) if error.is_not_found() => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    reader
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| EdgeError::Read {
            path: PathBuf::from("report.json"),
            source,
        })?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(EdgeError::TooLarge);
    }
    let mut report: QuotaReport = serde_json::from_slice(&bytes)?;
    if report.generated_unix_seconds > now {
        return Ok(());
    }
    if let Some(row) = report
        .accounts
        .iter_mut()
        .find(|r| r.account.adapter == adapter && r.account.account_key == key)
        && row.status == QuotaStatus::AuthRequired
    {
        row.status = if row.snapshot.is_some() {
            QuotaStatus::Stale
        } else {
            QuotaStatus::Unknown
        };
        if row
            .snapshot
            .as_ref()
            .is_some_and(|s| s.status == QuotaStatus::AuthRequired)
        {
            row.snapshot = None;
            row.status = QuotaStatus::Unknown;
            row.age_seconds = None;
        }
        row.error = None;
        row.refreshing = false;
        row.next_due_unix_seconds = Some(now);
        report
            .refreshing_ids
            .retain(|id| id != &format!("{key}/{adapter}"));
        report.next_due_unix_seconds = report
            .accounts
            .iter()
            .filter_map(|r| r.next_due_unix_seconds)
            .min();
        let elapsed =
            u64::try_from(now.saturating_sub(report.generated_unix_seconds)).unwrap_or(u64::MAX);
        for row in &mut report.accounts {
            if let Some(age) = &mut row.age_seconds {
                *age = age.saturating_add(elapsed);
            }
        }
        report.generated_unix_seconds = now;
        let bytes = serde_json::to_vec(&report)?;
        durable(provenant_os::fs::Directory::atomic_write_with_permissions(
            &directory,
            OsStr::new("report.json"),
            ".report",
            &bytes,
            0o600,
            PublishMode::Replace,
        )?)?;
        signal_quota(state_root);
    }
    Ok(())
}

/// Publish the quota generation after a committed quota write. The state root
/// is passed by each caller, so no signal depends on the directory's name.
fn signal_quota(state: &Path) {
    provenant_os::changes::hint(state, &[provenant_core::changes::Scope::Quota]);
}

fn open_readiness_account(state: &Path, key: &str) -> Result<Option<Directory>, EdgeError> {
    let root = match Directory::open_anchor(state) {
        Ok(root) => root,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut dir = root;
    for name in [READINESS_DIRECTORY, key] {
        dir = match dir.open_verified_directory(OsStr::new(name)) {
            Ok(next) => next,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        check_private(&dir)?;
    }
    Ok(Some(dir))
}

fn read_readiness_file(
    account_dir: &Directory,
    adapter: &str,
    key: &str,
) -> Result<Option<ReadinessFile>, EdgeError> {
    let name = format!("{adapter}.json");
    let reader = match account_dir.open_read(OsStr::new(&name)) {
        Ok(reader) => reader,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = reader.metadata()?;
    if meta.mode & 0o777 != 0o600 || meta.uid != provenant_os::fs::effective_uid() {
        return Err(EdgeError::Permissions);
    }
    let mut bytes = Vec::new();
    reader
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| EdgeError::Read {
            path: PathBuf::from(key).join(&name),
            source,
        })?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(QuotaError::Invalid("readiness bound").into());
    }
    match ReadinessFile::decode(&bytes, adapter, key) {
        Ok(file) => Ok(Some(file)),
        // A file from an older readiness shape is dropped until the next
        // observation rewrites it; damage in a current file stays an error.
        Err(error) => match older_readiness_version(&bytes) {
            Some(version) => {
                note_dropped_readiness(adapter, key, version);
                Ok(None)
            }
            None => Err(error.into()),
        },
    }
}

/// The schema version of a readiness file written by an older release.
fn older_readiness_version(bytes: &[u8]) -> Option<u64> {
    let version = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("schema_version")?
        .as_u64()?;
    (version < u64::from(provenant_quota::READINESS_SCHEMA_VERSION)).then_some(version)
}

/// One note per process and account for a dropped older readiness file.
fn note_dropped_readiness(adapter: &str, key: &str, version: u64) {
    static NOTED: std::sync::Mutex<std::collections::BTreeSet<(String, String)>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let first = NOTED
        .lock()
        .is_ok_and(|mut noted| noted.insert((adapter.to_owned(), key.to_owned())));
    if first {
        warn(
            Warning::new(
                LIVE_RECORD_FORMAT_CHANGED,
                format!(
                    "readiness for {adapter}/{key} is from an older release (schema {version}, now {}); dropped until the next observation",
                    provenant_quota::READINESS_SCHEMA_VERSION
                ),
             provenant_records::warning::detected_source(LIVE_RECORD_FORMAT_CHANGED))
            .subject(format!("{adapter}/{key}")),
        );
    }
}

/// Read one account's bounded readiness file for a shared display snapshot.
pub(crate) fn recorded_readiness_file(
    state: &Path,
    adapter: &str,
    key: &str,
) -> Result<Option<ReadinessFile>, EdgeError> {
    if !component(adapter) || !component(key) {
        return Err(QuotaError::Invalid("readiness scope").into());
    }
    open_readiness_account(state, key)?
        .map_or(Ok(None), |dir| read_readiness_file(&dir, adapter, key))
}

/// One account's readiness file, kept with its identity for status derivation.
pub(crate) struct OwnedReadiness {
    adapter: String,
    account_key: String,
    file: ReadinessFile,
}

/// Load every account's whole readiness file once, so status, the model list
/// and the display use the same observations. Store outages leave an account
/// without readiness evidence rather than failing the report.
pub(crate) fn recorded_readiness(
    state: &Path,
    records: &[provenant_quota::AccountRecord],
) -> Vec<OwnedReadiness> {
    records
        .iter()
        .filter_map(|record| {
            recorded_readiness_file(state, &record.account.adapter, &record.account.account_key)
                .ok()
                .flatten()
                .map(|file| OwnedReadiness {
                    adapter: record.account.adapter.clone(),
                    account_key: record.account.account_key.clone(),
                    file,
                })
        })
        .collect()
}

pub(crate) fn readiness_inputs(
    owned: &[OwnedReadiness],
) -> Vec<provenant_quota::ReadinessInput<'_>> {
    owned
        .iter()
        .map(|item| provenant_quota::ReadinessInput {
            adapter: &item.adapter,
            account_key: &item.account_key,
            file: &item.file,
        })
        .collect()
}

/// Resolve the freshness policy from the quota config domain, carrying the
/// layer that supplied its values so reports can show the source.
pub fn quota_freshness(
    origins: &std::collections::BTreeMap<String, provenant_config::Origin>,
    settings: &provenant_quota::Settings,
) -> provenant_quota::FreshnessPolicy {
    let configured = origins
        .keys()
        .any(|key| key.starts_with("domains.quota.freshness."));
    let source = if configured {
        provenant_quota::FreshnessSource::Config
    } else {
        provenant_quota::FreshnessSource::Default
    };
    provenant_quota::FreshnessPolicy::from_settings(settings.freshness).with_source(source)
}

/// The freshness policy for a writer that holds only the state directory (a
/// provider settlement, a launch reservation). It reads the same quota
/// domain the resolved config does, through the state-keyed reader, so the
/// derived readiness a writer publishes expires under the policy every
/// reader applies. An unreadable domain warns and keeps the defaults.
pub(crate) fn state_freshness(state: &Path) -> provenant_quota::FreshnessPolicy {
    match provenant_config::read_domain::<provenant_quota::Settings>(state, "quota") {
        Ok(settings) => provenant_quota::FreshnessPolicy::from_settings(settings.freshness),
        Err(error) => {
            warn(Warning::new(
                provenant_records::warning::CONFIG_UNAVAILABLE,
                format!("quota freshness settings unavailable ({error}); using defaults"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::CONFIG_UNAVAILABLE,
                ),
            ));
            provenant_quota::FreshnessPolicy::default()
        }
    }
}

/// The pools each model draws on, from the effective catalogue dispatch admits
/// with, so a report's servable flags agree with dispatch. An unreadable
/// catalogue warns and leaves models without pool scope.
fn catalogue_pools(roots: &Roots) -> impl Fn(&str, &str) -> Vec<String> {
    let catalogue = match crate::route::effective_catalogue(roots) {
        Ok(catalogue) => Some(catalogue),
        Err(error) => {
            warn(Warning::new(
                provenant_records::warning::MODEL_CATALOGUE_UNAVAILABLE,
                format!("model catalogue unavailable ({error}); model pools are not applied"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::MODEL_CATALOGUE_UNAVAILABLE,
                ),
            ));
            None
        }
    };
    move |adapter, model| {
        catalogue
            .as_ref()
            .zip(provenant_routing::ModelId::parse(&format!("{adapter}/{model}")).ok())
            .map(|(catalogue, id)| catalogue.admission_pools(&id))
            .unwrap_or_default()
    }
}

/// The readiness of one route, read without locks, directory creation or
/// provider I/O. A missing, stale, mismatched or damaged record is unknown;
/// nothing here reads as ready unless fresh evidence says so. Routing and the
/// route and host commands read through this.
pub(crate) fn read_readiness(
    state: &Path,
    scope: &ReadinessScope,
    now: i64,
    freshness: &provenant_quota::FreshnessPolicy,
) -> ReadinessRead {
    read_readiness_after_probe(state, scope, now, None, freshness)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoginEvidence {
    Verified(i64),
    Unverified(i64),
}

impl LoginEvidence {
    pub(crate) fn observed_at(self) -> i64 {
        match self {
            Self::Verified(at) | Self::Unverified(at) => at,
        }
    }
}

pub(crate) fn read_readiness_after_probe(
    state: &Path,
    scope: &ReadinessScope,
    now: i64,
    reprobe: Option<LoginEvidence>,
    freshness: &provenant_quota::FreshnessPolicy,
) -> ReadinessRead {
    if !component(&scope.adapter) || !component(&scope.account_key) {
        return ReadinessRead::unknown(ReadinessReason::InvalidEvidence);
    }
    let read = recorded_readiness_file(state, &scope.adapter, &scope.account_key);
    match read {
        Ok(Some(mut file)) => {
            if let Some(reprobe) = reprobe.filter(|evidence| evidence.observed_at() <= now) {
                let observed_at = reprobe.observed_at();
                file.records.retain(|record| {
                    !(record.scope.host == scope.host
                        && record.scope.adapter == scope.adapter
                        && record.scope.account_key == scope.account_key
                        && record.observed_unix_seconds < observed_at
                        && (matches!(
                            record.reason,
                            Some(ReadinessReason::SignedOut | ReadinessReason::LoginExpired)
                        ) || (matches!(reprobe, LoginEvidence::Verified(_))
                            && record.reason == Some(ReadinessReason::AccountMismatch))))
                });
                if file.login.as_ref().is_some_and(|login| {
                    login.scope.host == scope.host
                        && login.scope.adapter == scope.adapter
                        && login.scope.account_key == scope.account_key
                        && login.observed_unix_seconds <= observed_at
                }) {
                    file.login = None;
                }
            }
            file.get(scope, now, freshness)
        }
        Ok(None) => ReadinessRead::absent(),
        Err(_) => ReadinessRead::unknown(ReadinessReason::InvalidEvidence),
    }
}

/// Publish this host's readiness for the account just written, under the
/// quota lock the caller holds. Quota is the only writer: provider refusals
/// in the account record become unavailable observations, and clear when the
/// record stops holding them. A dropped account loses its file.
fn sync_readiness(state: &Path, intent: &UpdateIntent, now: i64) -> Result<(), EdgeError> {
    // Host-wide quota evidence has no project.
    let policy = provenant_config::policy::read(state, "", &Default::default());
    let freshness = state_freshness(state);
    let (adapter, key) = (&intent.account.adapter, &intent.account.account_key);
    let name = format!("{adapter}.json");
    let existing = open_readiness_account(state, key)?;
    let current = match &existing {
        Some(dir) => match read_readiness_file(dir, adapter, key) {
            Ok(file) => file,
            // A damaged file is rebuilt from the account record.
            Err(EdgeError::Quota(_)) => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let mut file = current.clone().unwrap_or_default();
    if intent.clear_provider_observations {
        file.records.clear();
        file.login = None;
    } else if let Some(record) = &intent.replacement {
        // Default policies date the clearing reading; a custom probe interval
        // only moves when a fresh reading stops counting as fresh.
        let policies = provenant_providers::quota_policies(provenant_providers::REGISTRY);
        let admission = Admission {
            freshness: &freshness,
            policy: &policy,
            policies: &policies,
            now_unix_seconds: now,
            records: std::slice::from_ref(record),
            pools: &[],
        };
        if let Some(reason) = intent.readiness_probe_result {
            let interval = policies
                .iter()
                .find(|policy| policy.adapter == adapter)
                .map_or(300, |policy| policy.timer_seconds);
            file.sync_probe_result(record, LOCAL_HOST, now, interval, reason, &freshness)?;
        }
        if let Some((expiry, interval)) = intent.login_probe_expiry {
            file.login = Some(LoginObservation {
                extra: Default::default(),
                scope: ReadinessScope {
                    extra: Default::default(),
                    host: LOCAL_HOST.into(),
                    adapter: adapter.clone(),
                    account_key: key.clone(),
                    route: provenant_quota::ReadinessRoute::Account,
                },
                observed_unix_seconds: now,
                valid_until_unix_seconds: now
                    .saturating_add(i64::try_from(interval.max(1)).unwrap_or(i64::MAX)),
                expires_unix_seconds: expiry,
            });
        }
        file.sync_refusals(record, LOCAL_HOST, &admission)?;
    } else {
        file.records.clear();
        file.login = None;
    }
    if file.records.is_empty() && file.login.is_none() {
        if let Some(dir) = existing {
            match dir.unlink(OsStr::new(&name)) {
                Ok(()) => dir.sync()?,
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
            drop(dir);
            let root = Directory::open_anchor(state)?;
            let readiness = root.open_verified_directory(OsStr::new(READINESS_DIRECTORY))?;
            let _ = readiness.rmdir(OsStr::new(key));
            let _ = readiness.sync();
        }
        return Ok(());
    }
    if current.as_ref() == Some(&file) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&file)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(QuotaError::Invalid("readiness bound").into());
    }
    let root = private(state)?;
    let readiness = child(&root, OsStr::new(READINESS_DIRECTORY))?;
    let account_dir = child(&readiness, OsStr::new(key))?;
    durable(provenant_os::fs::Directory::atomic_write_with_permissions(
        &account_dir,
        OsStr::new(&name),
        ".readiness",
        &bytes,
        0o600,
        PublishMode::Replace,
    )?)
}

fn write_intent(
    dir: &Directory,
    state: &Path,
    intent: &UpdateIntent,
    records: &mut Vec<AccountRecord>,
) -> Result<(), EdgeError> {
    write_intent_at(
        dir,
        state,
        intent,
        records,
        SystemClock::new().unix_seconds(),
    )
}

fn write_intent_at(
    dir: &Directory,
    state: &Path,
    intent: &UpdateIntent,
    records: &mut Vec<AccountRecord>,
    now: i64,
) -> Result<(), EdgeError> {
    let pos = records.iter().position(|r| {
        r.account.adapter == intent.account.adapter
            && r.account.account_key == intent.account.account_key
    });
    intent.check(pos.and_then(|p| records.get(p)))?;
    let account_dir = child(dir, OsStr::new(&intent.account.account_key))?;
    let name = format!("{}.json", intent.account.adapter);
    match &intent.replacement {
        Some(record) => {
            let bytes = serde_json::to_vec(record)?;
            if bytes.len() as u64 > MAX_RECORD_BYTES {
                return Err(QuotaError::Invalid("record bound").into());
            }
            durable(provenant_os::fs::Directory::atomic_write_with_permissions(
                &account_dir,
                OsStr::new(&name),
                ".quota",
                &bytes,
                0o600,
                PublishMode::Replace,
            )?)?;
            deferred::retire(dir, record)?;
            if let Some(p) = pos {
                records[p] = record.clone();
            } else {
                records.push(record.clone());
            }
        }
        None => {
            account_dir.unlink(OsStr::new(&name))?;
            account_dir.sync()?;
            drop(account_dir);
            let _ = dir.rmdir(OsStr::new(&intent.account.account_key));
            let _ = dir.sync();
            if let Some(p) = pos {
                records.remove(p);
            }
        }
    }
    // The account commit remains authoritative if derived publication fails.
    if let Err(error) = sync_readiness(state, intent, now) {
        warn(Warning::new(
            provenant_records::warning::QUOTA_READINESS_UNSYNCED,
            format!("could not sync quota readiness: {error}"),
            provenant_records::warning::detected_source(
                provenant_records::warning::QUOTA_READINESS_UNSYNCED,
            ),
        ));
    }
    signal_quota(state);
    Ok(())
}

fn clean_orphan_dirs(dir: &Directory) -> Result<(), EdgeError> {
    for entry in dir.entries()? {
        let entry = entry?;
        if entry == "report.json"
            || entry == "quota.lock"
            || entry == crate::quota_history::DIRECTORY
            || entry.to_str().is_some_and(|s| s.starts_with('.'))
        {
            continue;
        }
        if let Ok(account_dir) = dir.open_verified_directory(&entry) {
            let is_empty = account_dir.entries()?.next().is_none();
            drop(account_dir);
            if is_empty {
                let _ = dir.rmdir(&entry);
                let _ = dir.sync();
            }
        }
    }
    Ok(())
}
fn detections(
    registry: &[provenant_providers::Registration],
    configured: &[AccountScope],
    policy: &provenant_records::policy::Policy,
) -> Vec<Detection> {
    registry
        .iter()
        .filter(|r| r.quota_source.is_some())
        .map(|r| {
            let status = r
                .adapter
                .stream(None, policy)
                .and_then(|s| r.adapter.account(&s));
            Detection {
                adapter: r.adapter.id().into(),
                accounts: {
                    let accounts: Vec<_> = configured
                        .iter()
                        .filter(|a| a.adapter == r.adapter.id())
                        .cloned()
                        .collect();
                    (!accounts.is_empty()).then_some(accounts)
                },
                status: match status {
                    Ok(provenant_providers::AccountDetection::AuthRequired) => {
                        QuotaStatus::AuthRequired
                    }
                    _ if configured.iter().any(|a| a.adapter == r.adapter.id()) => {
                        QuotaStatus::Available
                    }
                    // An adapter with no registered account is never probed; say so
                    // rather than leaving it silently unknown.
                    _ => QuotaStatus::Unsupported,
                },
            }
        })
        .collect()
}
fn add_configured(records: &mut Vec<AccountRecord>, configured: &[AccountScope]) {
    for account in configured {
        if !records.iter().any(|r| {
            r.account.adapter == account.adapter && r.account.account_key == account.account_key
        }) {
            records.push(AccountRecord::empty(account.clone()));
        }
    }
}

/// Observe metadata only: neither credentials nor profile contents are opened.
fn credential_metadata(
    registration: &provenant_providers::accounts::Registration,
    home: Option<&Path>,
) -> Option<Vec<CredentialMetadata>> {
    let directory = &registration.directory;
    let spec = provenant_records::AdapterSpec::get(&registration.adapter);
    let mut paths = vec![directory.clone()];
    if let Some(spec) = spec {
        paths.extend(
            spec.login
                .credential_files
                .iter()
                .map(|name| directory.join(name)),
        );
        if spec.login.credential_profile_sibling {
            paths.push(directory.with_extension("json"));
        }
        if spec.login.credential_host_keychain
            && cfg!(target_os = "macos")
            && let Some(home) = home
        {
            paths.push(home.join("Library/Keychains/login.keychain-db"));
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let stat = match std::fs::metadata(&path) {
                Ok(metadata) => {
                    let metadata = provenant_os::fs::Metadata::from_std(metadata);
                    Some(CredentialStat {
                        extra: Default::default(),
                        device: metadata.device,
                        inode: metadata.inode,
                        mode: metadata.mode,
                        uid: metadata.uid,
                        size: metadata.size,
                        modified_ns: metadata.modified_ns,
                    })
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                // An inaccessible path is not a credential change.
                Err(_) => return None,
            };
            Some(CredentialMetadata {
                extra: Default::default(),
                path,
                stat,
            })
        })
        .collect()
}

fn refresh_auth_metadata(
    dir: &Directory,
    state: &Path,
    records: &mut Vec<AccountRecord>,
    entries: &provenant_providers::accounts::Settings,
    detected: &[Detection],
    tick: &QuotaTick,
    home: Option<&Path>,
) -> Result<(), EdgeError> {
    if !matches!(
        tick.trigger,
        schedule::Trigger::Panel | schedule::Trigger::Wake | schedule::Trigger::Manual
    ) {
        return Ok(());
    }
    for registration in entries
        .entries
        .values()
        .filter(|entry| tick.adapter.as_ref().is_none_or(|id| id == &entry.adapter))
    {
        let Some(metadata) = credential_metadata(registration, home) else {
            continue;
        };
        let account = AccountScope {
            extra: Default::default(),
            adapter: registration.adapter.clone(),
            account_key: registration.key.clone(),
            label: registration.label.clone(),
        };
        let current = records
            .iter()
            .find(|record| {
                record.account.adapter == account.adapter
                    && record.account.account_key == account.account_key
            })
            .cloned();
        let mut next = current
            .clone()
            .unwrap_or_else(|| AccountRecord::empty(account));
        if next.credential_metadata == metadata {
            continue;
        }
        let ambient_auth = detected.iter().any(|detection| {
            detection.adapter == next.account.adapter
                && detection.status == QuotaStatus::AuthRequired
                && detection.accounts.as_ref().is_some_and(|accounts| {
                    accounts.len() == 1 && accounts[0].account_key == next.account.account_key
                })
        });
        if next.last_error.is_some_and(ProbeFailure::repairable)
            || next
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.status == QuotaStatus::AuthRequired)
            || ambient_auth
        {
            // Consumed by reserve. A probe already in flight keeps its claim;
            // completion preserves this pending event for the next tick.
            next.auth_retry_pending = true;
        }
        next.credential_metadata = metadata;
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or(QuotaError::NumberOutOfRange)?;
        write_intent(
            dir,
            state,
            &UpdateIntent {
                account: next.account.clone(),
                expected: current,
                replacement: Some(next),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            records,
        )?;
    }
    Ok(())
}
/// Repair text for an agy account whose isolated keychain is missing. Without a registered entry the
/// expected path is unknown, so the text names the registry check instead of the path.
fn keychain_repair(
    entry: Option<&provenant_providers::accounts::Registration>,
    label: &str,
) -> String {
    let expected = entry.map_or_else(
        || "the account's isolated keychain (login.keychain-db under its registered directory; no registered agy account matches this row, check `provenant accounts list`)".to_string(),
        |entry| entry.directory.join("Library/Keychains/login.keychain-db").display().to_string(),
    );
    let label = entry.map_or(label, |entry| entry.label.as_str());
    format!(
        "expected {expected}; re-register with `provenant accounts register --adapter agy --directory ~ {label}` if this is the login-keychain account, or create the isolated keychain per docs/runbooks/providers.md"
    )
}
pub(crate) fn login_repair(entry: Option<&provenant_providers::accounts::Registration>) -> String {
    login_repair_with_expired_session(entry, false)
}

pub(crate) fn login_expired_repair(
    entry: Option<&provenant_providers::accounts::Registration>,
) -> String {
    login_repair_with_expired_session(entry, true)
}

fn login_repair_with_expired_session(
    entry: Option<&provenant_providers::accounts::Registration>,
    expired: bool,
) -> String {
    let Some(entry) = entry else {
        return "account-specific login remedy unavailable; check `provenant accounts list`".into();
    };
    let Some(directory) = entry.directory.to_str().filter(|path| {
        entry.directory.is_absolute() && !path.chars().any(char::is_control) && !path.contains('`')
    }) else {
        return "account-specific login remedy unavailable; check the registered directory".into();
    };
    let quoted = format!("'{}'", directory.replace('\'', "'\\''"));
    let Some(spec) = provenant_records::AdapterSpec::get(&entry.adapter) else {
        return "account-specific login remedy unavailable; consult the provider's sign-in instructions".into();
    };
    if expired
        && let (Some(refresh), Some(login)) = (spec.login.refresh_template, spec.login.template)
    {
        return format!(
            "try a short interactive session with `{}`; if that does not refresh the login, run `{}` interactively",
            refresh.replace("{directory}", &quoted),
            login.replace("{directory}", &quoted),
        );
    }
    if let Some(template) = spec.login.template {
        format!(
            "run `{}` interactively",
            template.replace("{directory}", &quoted)
        )
    } else if !spec.login.hint.is_empty() {
        format!(
            "consult the provider's sign-in instructions (`{}`)",
            spec.login.hint
        )
    } else {
        "account-specific login remedy unavailable; consult the provider's sign-in instructions"
            .into()
    }
}

/// Assemble account-scoped login facts from one configuration and cache snapshot.
pub(crate) fn account_login_diagnostic<'a>(
    entries: impl IntoIterator<Item = &'a provenant_providers::accounts::Registration>,
    records: &[AccountRecord],
    adapter: &str,
    key: Option<&str>,
    reason: &provenant_records::RouteExclusionReason,
) -> String {
    let entry = entries
        .into_iter()
        .find(|entry| entry.adapter == adapter && Some(entry.key.as_str()) == key);
    let last = records
        .iter()
        .find(|record| {
            record.account.adapter == adapter && Some(record.account.account_key.as_str()) == key
        })
        .and_then(|record| record.snapshot.as_ref())
        .map(|snapshot| snapshot.observed_unix_seconds);
    login_diagnostic(entry, last, reason)
}

/// A lane's launch-time token copy was refused at start before doing any work.
pub(crate) fn lane_token_refused_diagnostic<'a>(
    entries: impl IntoIterator<Item = &'a provenant_providers::accounts::Registration>,
    adapter: &str,
    key: Option<&str>,
) -> String {
    let entry = entries
        .into_iter()
        .find(|entry| entry.adapter == adapter && Some(entry.key.as_str()) == key);
    let account = entry.map_or_else(
        || "account unavailable".to_owned(),
        |entry| {
            format!(
                "{} [{}]",
                entry.label.escape_debug(),
                entry.adapter.escape_debug()
            )
        },
    );
    let repair = login_repair(entry);
    format!(
        "{account}: this lane's access token was refused at start before doing any work; {repair}, or register a long-lived lane token (docs/runbooks/providers.md)"
    )
}

/// A lane's launch-time token copy was lost; the account login itself passed
/// its probe at launch, so the remedy is a fresh attempt, not a login.
pub(crate) fn lane_token_lost_diagnostic<'a>(
    entries: impl IntoIterator<Item = &'a provenant_providers::accounts::Registration>,
    adapter: &str,
    key: Option<&str>,
) -> String {
    let account = entries
        .into_iter()
        .find(|entry| entry.adapter == adapter && Some(entry.key.as_str()) == key)
        .map_or_else(
            || "account unavailable".to_owned(),
            |entry| {
                format!(
                    "{} [{}]",
                    entry.label.escape_debug(),
                    entry.adapter.escape_debug()
                )
            },
        );
    format!(
        "{account}: this lane's access token was revoked or expired mid-run (the host renewed or the token lapsed); the account login is not the cause. A writer continues from its handoff on a new token; register a long-lived lane token to avoid this (docs/runbooks/providers.md)"
    )
}

/// The account's registered lane token was rejected by the provider. The
/// remedy is to recreate it with `claude setup-token`, not to continue on
/// the dead token.
pub(crate) fn registered_lane_token_diagnostic<'a>(
    entries: impl IntoIterator<Item = &'a provenant_providers::accounts::Registration>,
    adapter: &str,
    key: Option<&str>,
) -> String {
    let account = entries
        .into_iter()
        .find(|entry| entry.adapter == adapter && Some(entry.key.as_str()) == key)
        .map_or_else(
            || "account unavailable".to_owned(),
            |entry| {
                format!(
                    "{} [{}]",
                    entry.label.escape_debug(),
                    entry.adapter.escape_debug()
                )
            },
        );
    format!(
        "{account}: the registered lane token was rejected and should be recreated with `claude setup-token` (docs/runbooks/providers.md)"
    )
}

/// Diagnostic facts are account-scoped and contain no provider output.
pub(crate) fn login_diagnostic(
    entry: Option<&provenant_providers::accounts::Registration>,
    last_success: Option<i64>,
    reason: &provenant_records::RouteExclusionReason,
) -> String {
    let account = entry.map_or_else(
        || "account unavailable".to_owned(),
        |entry| {
            format!(
                "{} [{}]",
                entry.label.escape_debug(),
                entry.adapter.escape_debug()
            )
        },
    );
    let cause = match reason {
        provenant_records::RouteExclusionReason::LoginExpired => "login expired",
        provenant_records::RouteExclusionReason::AccountMismatch => {
            "signed-in account differs from registration"
        }
        _ => "login required",
    };
    let observed = last_success
        .and_then(|at| jiff::Timestamp::from_second(at).ok())
        .map_or_else(|| "unknown".to_owned(), |at| at.to_string());
    format!(
        "{account}: {cause}; last successful observation {observed}; {}",
        if *reason == provenant_records::RouteExclusionReason::LoginExpired {
            login_expired_repair(entry)
        } else {
            login_repair(entry)
        }
    )
}
/// Attaches menu bar choices from config; hidden and order are applied by the app.
fn decorate(
    report: &mut QuotaReport,
    accounts: &provenant_providers::accounts::Settings,
    display: &Display,
) {
    report.display = display.clone();
    report.display_icon_warning =
        if display.icon != MOST_CONSTRAINED && !accounts.entries.contains_key(&display.icon) {
            report.display.icon = MOST_CONSTRAINED.into();
            Some(format!(
                "display.icon names unregistered account '{}'; using most_constrained",
                display.icon
            ))
        } else {
            None
        };
    for row in &mut report.accounts {
        let entry = accounts.entries.values().find(|entry| {
            entry.adapter == row.account.adapter && entry.key == row.account.account_key
        });
        row.repair = match row.error {
            Some(ProbeFailure::IsolatedKeychainUnavailable) => {
                Some(keychain_repair(entry, &row.account.label))
            }
            Some(ProbeFailure::LoginExpired) => Some(login_expired_repair(entry)),
            Some(ProbeFailure::Auth | ProbeFailure::AccountMismatch) => Some(login_repair(entry)),
            None if row.status == QuotaStatus::AuthRequired => Some(login_repair(entry)),
            _ => None,
        };
        row.display = accounts
            .entries
            .iter()
            .find(|(_, e)| e.adapter == row.account.adapter && e.key == row.account.account_key)
            .map(|(id, e)| RowDisplay {
                id: id.clone(),
                name: e.display_name.clone(),
                hidden: e.hidden,
                order: e.order,
                headline: e.headline,
            });
    }
}

/// Project the same account-scoped expiry evidence for human and JSON output.
fn decorate_login(
    report: &mut QuotaReport,
    state: &Path,
    accounts: &provenant_providers::accounts::Settings,
    warning_seconds: u64,
    now: i64,
    freshness: &provenant_quota::FreshnessPolicy,
) {
    for row in &mut report.accounts {
        row.readiness = Some(read_readiness(
            state,
            &ReadinessScope {
                extra: Default::default(),
                host: LOCAL_HOST.into(),
                adapter: row.account.adapter.clone(),
                account_key: row.account.account_key.clone(),
                route: provenant_quota::ReadinessRoute::Account,
            },
            now,
            freshness,
        ));
        row.login_expiry = Some(login_expiry_at(state, &row.account, warning_seconds, now));
        if row.repair.is_none()
            && row.error != Some(provenant_quota::ProbeFailure::Network)
            && row.login_expiry.as_ref().is_some_and(|view| {
                matches!(
                    view.state,
                    LoginExpiryState::Expiring | LoginExpiryState::Expired
                )
            })
        {
            let entry = accounts.entries.values().find(|entry| {
                entry.adapter == row.account.adapter && entry.key == row.account.account_key
            });
            row.repair = Some(
                if row
                    .login_expiry
                    .as_ref()
                    .is_some_and(|view| view.state == LoginExpiryState::Expired)
                {
                    login_expired_repair(entry)
                } else {
                    login_repair(entry)
                },
            );
        }
    }
}
fn login_expiry_at(
    state: &Path,
    account: &AccountScope,
    warning_seconds: u64,
    now: i64,
) -> LoginExpiryView {
    let observation = (component(&account.adapter) && component(&account.account_key))
        .then(|| open_readiness_account(state, &account.account_key))
        .transpose()
        .ok()
        .flatten()
        .flatten()
        .and_then(|dir| {
            read_readiness_file(&dir, &account.adapter, &account.account_key)
                .ok()
                .flatten()
        })
        .and_then(|file| file.login)
        .filter(|login| login.scope.host == LOCAL_HOST);
    let status = observation
        .as_ref()
        .map_or(LoginExpiryState::Unknown, |item| {
            item.state(now, warning_seconds)
        });
    LoginExpiryView {
        state: status,
        expires_unix_seconds: observation.as_ref().and_then(|item| {
            (status != LoginExpiryState::Unknown)
                .then_some(item.expires_unix_seconds)
                .flatten()
        }),
        observed_unix_seconds: observation.map(|item| item.observed_unix_seconds),
    }
}

/// Read account login facts for doctor without probing providers or credentials.
pub fn recorded_login_rows(roots: &Roots) -> Result<Vec<AccountRow>, String> {
    recorded_login_rows_inner(roots).map_err(|error| error.to_string())
}
fn recorded_login_rows_inner(roots: &Roots) -> Result<Vec<AccountRow>, EdgeError> {
    // Quota commands are host-wide and have no project.
    let policy = provenant_config::policy::read(roots.state.as_path(), "", &Default::default());
    let resolved = crate::config_reads::read_for(roots, "quota")?;
    let freshness = quota_freshness(&resolved.origins, &resolved.domains.quota);
    let domains = resolved.domains;
    let accounts = domains.accounts.unique_accounts();
    let mut configured: Vec<_> = accounts
        .entries
        .values()
        .map(|entry| AccountScope {
            extra: Default::default(),
            adapter: entry.adapter.clone(),
            account_key: entry.key.clone(),
            label: entry.label.clone(),
        })
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    configured
        .retain(|account| seen.insert((account.adapter.clone(), account.account_key.clone())));
    let mut records = read_cache(roots)?;
    records.retain(|record| {
        configured.iter().any(|account| {
            account.adapter == record.account.adapter
                && account.account_key == record.account.account_key
        })
    });
    add_configured(&mut records, &configured);
    let now = SystemClock::new().unix_seconds();
    let policies =
        provenant_providers::scheduling_policies(&domains.quota, provenant_providers::REGISTRY);
    let owned = recorded_readiness(roots.state.as_path(), &records);
    let inputs = readiness_inputs(&owned);
    let mut report = schedule::report(
        schedule::ReportInputs {
            pools: &catalogue_pools(roots),
            policies: &policies,
            records: &records,
            detections: &[],
            policy: &policy,
            freshness: &freshness,
            readiness: &inputs,
        },
        &QuotaQuery { adapter: None },
        now,
        String::new(),
    )?;
    decorate(&mut report, &accounts, &domains.quota.display);
    decorate_login(
        &mut report,
        roots.state.as_path(),
        &accounts,
        domains.quota.login_expiry_warning_seconds,
        now,
        &freshness,
    );
    Ok(report.accounts)
}
/// A registration is a credential event for its account: the recorded reading,
/// failed or not, is replaced by a fresh probe now rather than after its
/// backoff. Other due accounts of the adapter are refreshed by the same tick.
pub fn probe_registered(
    roots: &Roots,
    registry: &[provenant_providers::Registration],
    effects: &dyn QuotaEffects,
    account: &AccountScope,
) -> Result<QuotaReport, String> {
    probe_account(roots, registry, effects, account).map_err(|error| error.to_string())
}
fn probe_account(
    roots: &Roots,
    registry: &[provenant_providers::Registration],
    effects: &dyn QuotaEffects,
    account: &AccountScope,
) -> Result<QuotaReport, EdgeError> {
    if !registry
        .iter()
        .any(|r| r.quota_source.is_some() && r.adapter.id() == account.adapter)
    {
        return Err(EdgeError::Adapter);
    }
    {
        let root = private(roots.state.as_path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let Some(_lock) = try_quota_lock(&dir)? else {
            return execute(
                &Quota::Show(Filter {
                    adapter: Some(account.adapter.clone()),
                }),
                roots,
                registry,
                effects,
            )
            .map(|(report, _)| report);
        };
        let mut records = read_records(&dir)?;
        let current = records
            .iter()
            .find(|record| {
                record.account.adapter == account.adapter
                    && record.account.account_key == account.account_key
            })
            .cloned();
        let mut next = current
            .clone()
            .unwrap_or_else(|| AccountRecord::empty(account.clone()));
        if !next.auth_retry_pending {
            // Consumed by reserve, exactly as a credential change is.
            next.auth_retry_pending = true;
            next.revision = next
                .revision
                .checked_add(1)
                .ok_or(QuotaError::NumberOutOfRange)?;
            write_intent(
                &dir,
                roots.state.as_path(),
                &UpdateIntent {
                    account: next.account.clone(),
                    expected: current,
                    replacement: Some(next),
                    clear_provider_observations: false,
                    readiness_probe_result: None,
                    login_probe_expiry: None,
                },
                &mut records,
            )?;
        }
    }
    execute(
        &Quota::Tick {
            adapter: Filter {
                adapter: Some(account.adapter.clone()),
            },
            trigger: Trigger::Manual,
            power: Power::Ac,
        },
        roots,
        registry,
        effects,
    )
    .map(|(report, _)| report)
}
pub(crate) fn execute(
    command: &Quota,
    roots: &Roots,
    registry: &[provenant_providers::Registration],
    effects: &dyn QuotaEffects,
) -> Result<(QuotaReport, bool), EdgeError> {
    // Quota commands are host-wide and have no project.
    let policy = provenant_config::policy::read(roots.state.as_path(), "", &Default::default());
    let all = Filter { adapter: None };
    let (filter, tick) = match command {
        Quota::Show(filter) => (filter, None),
        // Dispatched by `run` before execute; these arms only read the cache.
        Quota::History { .. } | Quota::Clear { .. } => (&all, None),
        Quota::Display { headline, icon } => {
            crate::accounts::set_quota_display(roots, headline.map(Into::into), icon.as_deref())
                .map_err(EdgeError::Display)?;
            (&all, None)
        }
        Quota::Tick {
            adapter,
            trigger,
            power,
        } => (
            adapter,
            Some(QuotaTick {
                adapter: adapter.adapter.clone(),
                trigger: (*trigger).into(),
                power: (*power).into(),
            }),
        ),
    };
    if filter
        .adapter
        .as_ref()
        .is_some_and(|id| !registry.iter().any(|r| r.adapter.id() == id))
    {
        return Err(EdgeError::Adapter);
    }
    let resolved = crate::config_reads::read_for(roots, "quota")?;
    let freshness = quota_freshness(&resolved.origins, &resolved.domains.quota);
    let domains = resolved.domains;
    let (settings, entries) = (domains.quota, domains.accounts);
    let clock = SystemClock::new();
    let now = clock
        .wall_now()
        .map_err(|_| EdgeError::Time)?
        .as_timestamp()
        .as_second();
    let path = roots.state.as_path().join("quota/report.json");
    let report_path = path.to_str().ok_or(EdgeError::Path)?.to_owned();
    let policies = provenant_providers::scheduling_policies(&settings, registry);
    let configured = effects.accounts()?;
    let detected = detections(registry, &configured, &policy);
    let query = QuotaQuery {
        adapter: filter.adapter.clone(),
    };
    let Some(tick) = tick else {
        let mut records = read_cache(roots)?;
        add_configured(&mut records, &configured);
        settings.apply_calibration(&mut records, now);
        let owned = recorded_readiness(roots.state.as_path(), &records);
        let inputs = readiness_inputs(&owned);
        let mut report = schedule::report(
            schedule::ReportInputs {
                pools: &catalogue_pools(roots),
                policies: &policies,
                records: &records,
                detections: &detected,
                policy: &policy,
                freshness: &freshness,
                readiness: &inputs,
            },
            &query,
            now,
            report_path,
        )?;
        decorate(&mut report, &entries, &settings.display);
        decorate_login(
            &mut report,
            roots.state.as_path(),
            &entries,
            settings.login_expiry_warning_seconds,
            now,
            &freshness,
        );
        return Ok((report, false));
    };
    let root = private(roots.state.as_path())?;
    let dir = child(&root, OsStr::new("quota"))?;
    let lock = || try_quota_lock(&dir);
    let plan = {
        let Some(_lock) = lock()? else {
            return execute(
                &Quota::Show(Filter {
                    adapter: filter.adapter.clone(),
                }),
                roots,
                registry,
                effects,
            );
        };
        let mut records = read_records(&dir)?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        refresh_auth_metadata(
            &dir,
            roots.state.as_path(),
            &mut records,
            &entries,
            &detected,
            &tick,
            home.as_deref(),
        )?;
        let missing_readiness: Vec<_> = detected
            .iter()
            .filter_map(|detection| detection.accounts.as_ref())
            .flatten()
            .filter(|account| {
                recorded_readiness_file(
                    roots.state.as_path(),
                    &account.adapter,
                    &account.account_key,
                )
                .is_ok_and(|file| file.is_none())
            })
            .map(|account| (account.adapter.clone(), account.account_key.clone()))
            .collect();
        let plan = schedule::plan_tick_with_settings(
            &policies,
            &records,
            &detected,
            &tick,
            now,
            &settings,
            &missing_readiness,
        )?;
        for drop in &plan.drops {
            write_intent(&dir, roots.state.as_path(), drop, &mut records)?;
        }
        clean_orphan_dirs(&dir)?;
        plan
    };
    let mut probed = false;
    for account in plan.batches.iter().flatten() {
        let at = clock
            .wall_now()
            .map_err(|_| EdgeError::Time)?
            .as_timestamp()
            .as_second();
        if at >= plan.deadline_unix_seconds - 1 {
            break;
        }
        let token = format!("quota-{}-{at}", std::process::id());
        let current = {
            let Some(_lock) = lock()? else { continue };
            let mut records = read_records(&dir)?;
            let current = records
                .iter()
                .find(|r| {
                    r.account.adapter == account.adapter
                        && r.account.account_key == account.account_key
                })
                .cloned();
            let missing_readiness = recorded_readiness_file(
                roots.state.as_path(),
                &account.adapter,
                &account.account_key,
            )
            .is_ok_and(|file| file.is_none());
            let trigger = schedule::trigger_for_readiness(
                &policies,
                current.as_ref(),
                tick.trigger,
                tick.power,
                missing_readiness,
                &freshness,
            )?;
            let intent = match schedule::reserve(
                &policies,
                current.as_ref(),
                account,
                at,
                &token,
                provenant_quota::schedule::Due {
                    trigger,
                    power: tick.power,
                },
                &freshness,
            ) {
                Ok(intent) => intent,
                Err(QuotaError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            };
            write_intent(&dir, roots.state.as_path(), &intent, &mut records)?;
            probed = true;
            current
        };
        // The durable claim owns this probe; never hold quota.lock across host I/O.
        let source = registry
            .iter()
            .filter_map(|r| r.quota_source)
            .find(|s| s.adapter_id() == account.adapter);
        let mut login_expiry = None;
        let mut auth_state = None;
        let outcome = match source {
            Some(source) => {
                let probe_deadline = schedule::probe_deadline(plan.deadline_unix_seconds, at)?;
                let input = QuotaProbeInput {
                    now_unix_seconds: at,
                    deadline_unix_seconds: probe_deadline,
                    authority_ref: Some("configured-local-quota".into()),
                };
                source
                    .probe(account, &input)
                    .map_err(|_| ProbeFailure::Disabled)
                    .and_then(|probe| {
                        let capture = effects.capture(&probe, current.as_ref());
                        login_expiry = effects.login_expiry_unix_seconds();
                        let access_token_expiry = effects.access_token_expiry_unix_seconds();
                        let signed_in = effects.signed_in();
                        if access_token_expiry.is_some() || signed_in.is_some() {
                            auth_state = Some(AuthState {
                                extra: Default::default(),
                                access_token_expiry_unix_seconds: access_token_expiry,
                                signed_in,
                                refresh_pending: effects.refresh_pending(),
                                observed_unix_seconds: Some(at),
                            });
                        }
                        let capture = capture?;
                        source
                            .decode(&probe, &capture)
                            .map_err(|_| ProbeFailure::Malformed)
                    })
            }
            None => Err(ProbeFailure::Disabled),
        };
        let login_verified = auth_state
            .as_ref()
            .is_some_and(|auth| auth.signed_in == Some(true));
        let readiness_reason = match outcome.as_ref() {
            // Auth status was verified; deferral must not publish an
            // unavailable account and prevent launch from doing the refresh.
            Err(ProbeFailure::RefreshDeferred) | Ok(_) => None,
            Err(failure) => Some(effects.readiness_reason(*failure)),
        };
        let finished = clock
            .wall_now()
            .map_err(|_| EdgeError::Time)?
            .as_timestamp()
            .as_second();
        let Some(_lock) = lock()? else { continue };
        let mut records = read_records(&dir)?;
        if finished <= schedule::probe_deadline(plan.deadline_unix_seconds, at)?
            && let Some(reserved) = records.iter().find(|r| {
                r.account.adapter == account.adapter && r.account.account_key == account.account_key
            })
        {
            match schedule::complete(reserved, &token, finished, outcome, None) {
                Ok(mut complete) => {
                    if let Some(replacement) = complete.replacement.as_mut() {
                        if login_verified
                            && !replacement
                                .last_error
                                .is_some_and(ProbeFailure::needs_login)
                        {
                            replacement.auth_verified_unix_seconds = Some(at);
                        }
                        // An unobserved login cannot inherit an older signed-in
                        // assertion after a failed or missing probe.
                        replacement.auth_state = if replacement
                            .last_error
                            .is_some_and(ProbeFailure::needs_login)
                        {
                            None
                        } else {
                            auth_state
                        };
                    }
                    // A later failure cannot disprove a previously verified
                    // mismatch: publish the same sticky reason as the account
                    // record until a successful probe establishes recovery.
                    let reason = if complete.replacement.as_ref().is_some_and(|record| {
                        record.last_error == Some(ProbeFailure::AccountMismatch)
                    }) {
                        Some(ReadinessReason::AccountMismatch)
                    } else {
                        readiness_reason
                    };
                    complete.readiness_probe_result = Some(reason);
                    let interval = policies
                        .iter()
                        .find(|policy| policy.adapter == account.adapter)
                        .map_or(300, |policy| policy.timer_seconds);
                    complete.login_probe_expiry = Some((login_expiry, interval));
                    write_intent(&dir, roots.state.as_path(), &complete, &mut records)?;
                    // Best effort: a history fault never fails the refresh.
                    if let Some(snapshot) = complete
                        .replacement
                        .as_ref()
                        .and_then(|record| record.snapshot.as_ref())
                    {
                        let _ = crate::quota_history::record(
                            &dir,
                            snapshot,
                            settings.history_max_bytes,
                        );
                    }
                    // A reading that proves headroom retires the refusals it
                    // supersedes. Best effort like the history append: a
                    // failure here must not fail an otherwise good refresh.
                    let _ = ReadingClear {
                        dir: &dir,
                        state: roots.state.as_path(),
                        records: &mut records,
                        policy: &policy,
                        policies: &policies,
                    }
                    .run(&account.adapter, &account.account_key, finished);
                }
                Err(QuotaError::Conflict) => {} // A newer claim or observation owns the record.
                Err(error) => return Err(error.into()),
            }
        }
    }
    let Some(_lock) = lock()? else {
        return execute(
            &Quota::Show(Filter {
                adapter: filter.adapter.clone(),
            }),
            roots,
            registry,
            effects,
        );
    };
    let mut records = read_records(&dir)?;
    add_configured(&mut records, &configured);
    let now = clock
        .wall_now()
        .map_err(|_| EdgeError::Time)?
        .as_timestamp()
        .as_second();
    settings.apply_calibration(&mut records, now);
    let owned = recorded_readiness(roots.state.as_path(), &records);
    let inputs = readiness_inputs(&owned);
    let mut report = schedule::report(
        schedule::ReportInputs {
            pools: &catalogue_pools(roots),
            policies: &policies,
            records: &records,
            detections: &detected,
            policy: &policy,
            freshness: &freshness,
            readiness: &inputs,
        },
        &QuotaQuery { adapter: None },
        now,
        report_path,
    )?;
    decorate(&mut report, &entries, &settings.display);
    decorate_login(
        &mut report,
        roots.state.as_path(),
        &entries,
        settings.login_expiry_warning_seconds,
        now,
        &freshness,
    );
    let bytes = serde_json::to_vec(&report)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(EdgeError::TooLarge);
    }
    durable(provenant_os::fs::Directory::atomic_write_with_permissions(
        &dir,
        OsStr::new("report.json"),
        ".report",
        &bytes,
        0o600,
        PublishMode::Replace,
    )?)?;
    signal_quota(roots.state.as_path());
    // Publish all accounts even when the caller requests a filtered projection.
    let mut shown = schedule::report(
        schedule::ReportInputs {
            pools: &catalogue_pools(roots),
            policies: &policies,
            records: &records,
            detections: &detected,
            policy: &policy,
            freshness: &freshness,
            readiness: &inputs,
        },
        &query,
        now,
        report.report_path.clone(),
    )?;
    decorate(&mut shown, &entries, &settings.display);
    decorate_login(
        &mut shown,
        roots.state.as_path(),
        &entries,
        settings.login_expiry_warning_seconds,
        now,
        &freshness,
    );
    // Fabric delivery must not hold the quota lock. A deterministic operation
    // ID makes retry safe if the process stops after delivery.
    drop(_lock);
    if !crate::fabric::in_lane()
        && let Err(error) = notice::deliver(
            roots,
            &report,
            settings.login_expiry_warning_seconds,
            &clock,
        )
    {
        warn(Warning::new(
            provenant_records::warning::LOGIN_RECORD_UNRETAINED,
            format!("could not deliver login expiry notice: {error}"),
            provenant_records::warning::detected_source(
                provenant_records::warning::LOGIN_RECORD_UNRETAINED,
            ),
        ));
    }
    Ok((shown, probed))
}
/// Chair sessions the SessionStart hook recorded in `[since, until)`, with the
/// tokens read from their transcripts. Provider identity remains the identity
/// evidence stored with the session; config paths are used only to locate transcripts.
pub(crate) fn chair_sessions_with_usage(
    roots: &Roots,
    home: Option<&Path>,
    since: jiff::Timestamp,
    until: jiff::Timestamp,
) -> Result<Vec<provenant_telemetry::usage::ChairSession>, EdgeError> {
    use std::path::Component;
    let accounts = crate::config_reads::read_for(roots, "quota")?
        .domains
        .accounts;
    let mut chairs = provenant_telemetry::usage::chair_sessions(roots, since, until)?;
    provenant_telemetry::attach_chair_usage(&mut chairs, |chair| {
        accounts
            .entries
            .values()
            .find(|entry| match &chair.account_identity.identity {
                provenant_records::Identity::Known {
                    provider,
                    account_key,
                } => {
                    entry.adapter == chair.adapter
                        && entry.adapter.as_str() == provider.as_str()
                        && entry.key.as_str() == account_key.as_str()
                }
                provenant_records::Identity::Unknown { .. } => false,
            })
            .map(|entry| entry.directory.clone())
            .or_else(|| {
                // The hook records only a plain relative path under home.
                let relative = Path::new(chair.config.as_deref()?);
                relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                    .then(|| home.map(|home| home.join(relative)))
                    .flatten()
            })
    });
    Ok(chairs)
}

/// Schema of `quota history --json`.
const HISTORY_SCHEMA_VERSION: u64 = 1;

fn history_report(
    roots: &Roots,
    query: &crate::quota_history::Query,
    limit: u32,
) -> Result<(serde_json::Value, String), EdgeError> {
    let clock = SystemClock::new();
    let now = clock
        .wall_now()
        .map_err(|_| EdgeError::Time)?
        .as_timestamp()
        .as_second();
    let accounts = crate::config_reads::read_for(roots, "quota")?
        .domains
        .accounts;
    let mut records = crate::quota_history::read(roots.state.as_path(), query)?;
    let total = records.len();
    let limit = limit as usize;
    if total > limit {
        records.drain(..total - limit);
    }
    // One price lookup per record serves both the JSON and the table.
    let prices: Vec<Option<PlanPrice>> = records
        .iter()
        .map(|record| {
            accounts
                .entries
                .values()
                .find(|e| e.adapter == record.provider && e.key == record.account_key)
                .and_then(|e| price_in_force(&e.plans, record.observed_unix_seconds))
                .cloned()
        })
        .collect();
    let readings: Vec<serde_json::Value> = records
        .iter()
        .zip(&prices)
        .map(|(record, price)| {
            let mut value = serde_json::to_value(record)?;
            value["plan_price"] = serde_json::to_value(price)?;
            Ok(value)
        })
        .collect::<Result<_, serde_json::Error>>()?;
    let data = serde_json::json!({
        "schema_version": HISTORY_SCHEMA_VERSION,
        "generated_unix_seconds": now,
        "count": readings.len(),
        "matched": total,
        "truncated": total > readings.len(),
        "readings": readings,
    });
    if serde_json::to_vec(&data)?.len() as u64 > 16 * MAX_RECORD_BYTES {
        return Err(EdgeError::HistoryTooLarge);
    }
    Ok((data, history_human(&records, &prices)))
}

fn history_human(records: &[HistoryRecord], prices: &[Option<PlanPrice>]) -> String {
    if records.is_empty() {
        return "Quota history: no readings\n".into();
    }
    let mut human = format!("Quota history: {} readings\n", records.len());
    for (record, price) in records.iter().zip(prices) {
        let when = jiff::Timestamp::from_second(record.observed_unix_seconds).map_or_else(
            |_| "?".into(),
            |t| t.strftime("%Y-%m-%d %H:%M:%SZ").to_string(),
        );
        human.push_str(&format!(
            "{when}  {} [{}]  {}",
            record.label.escape_debug(),
            record.provider,
            record.plan.as_deref().unwrap_or("-").escape_debug()
        ));
        for window in &record.windows {
            human.push_str(&format!(
                "  {} {}.{:02}%",
                window.pool.escape_debug(),
                window.used_basis_points / 100,
                window.used_basis_points % 100
            ));
        }
        if let Some(balance) = &record.credit_balance {
            human.push_str(&format!("  credit {}", balance.escape_debug()));
        }
        if let Some(plan) = price {
            human.push_str(&format!(
                "  {} {} {}/mo",
                plan.name.escape_debug(),
                plan.price,
                plan.currency
            ));
        }
        for marker in &record.markers {
            match marker.kind {
                MarkerKind::Reset => human.push_str(&format!(
                    "  RESET {}",
                    marker.pool.as_deref().unwrap_or("").escape_debug()
                )),
                MarkerKind::PlanChange => human.push_str(&format!(
                    "  PLAN CHANGE {} -> {}",
                    marker.from.as_deref().unwrap_or("-").escape_debug(),
                    marker.to.as_deref().unwrap_or("-").escape_debug()
                )),
            }
        }
        human.push('\n');
    }
    human
}

/// Remove recorded refusals for an account (optionally one model) and report
/// exactly what was cleared. Each removal is recorded with source `manual`.
fn clear_report(
    state: &Path,
    account: &str,
    model: Option<&str>,
    now: i64,
) -> Result<(serde_json::Value, String), EdgeError> {
    let root = match Directory::open_anchor(state) {
        Ok(root) => root,
        Err(error) if error.is_not_found() => {
            return Ok(clear_envelope(account, model, now, Vec::new(), false));
        }
        Err(error) => return Err(error.into()),
    };
    let directory = match root.open_verified_directory(OsStr::new("quota")) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => {
            return Ok(clear_envelope(account, model, now, Vec::new(), false));
        }
        Err(error) => return Err(error.into()),
    };
    check_private(&root)?;
    let Some(_lock) = try_quota_lock(&directory)? else {
        // Another writer owns the quota ledger. Report honestly instead of
        // clearing a stale record; the owner can repeat the command.
        return Ok(clear_envelope(account, model, now, Vec::new(), true));
    };
    let mut records = read_records(&directory)?;
    let mut removed = Vec::new();
    for index in 0..records.len() {
        if records[index].account.label != account && records[index].account.account_key != account
        {
            continue;
        }
        let prefix = format!("{}/", records[index].account.adapter);
        let wanted = |refusal: &Refusal| {
            model.is_none_or(|requested| {
                refusal.model == requested.strip_prefix(&prefix).unwrap_or(requested)
            })
        };
        let mut next = records[index].clone();
        let cleared =
            provenant_quota::clear_refusals(&mut next, now, RefusalClearSource::Manual, wanted)?;
        if cleared.is_empty() {
            continue;
        }
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or(QuotaError::NumberOutOfRange)?;
        next.validate()?;
        let intent = UpdateIntent {
            account: next.account.clone(),
            expected: Some(records[index].clone()),
            replacement: Some(next),
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        };
        intent.check(Some(&records[index]))?;
        write_intent(&directory, state, &intent, &mut records)?;
        removed.extend(cleared);
    }
    Ok(clear_envelope(account, model, now, removed, false))
}

fn clear_envelope(
    account: &str,
    model: Option<&str>,
    now: i64,
    removed: Vec<RefusalClearing>,
    busy: bool,
) -> (serde_json::Value, String) {
    let count = removed.len();
    let cleared = removed
        .iter()
        .map(|entry| {
            serde_json::json!({
                "adapter": entry.account.adapter,
                "account_key": entry.account.account_key,
                "model": entry.model,
                "pool": entry.pool,
                "observed_unix_seconds": entry.observed_unix_seconds,
                "source": entry.source.as_str(),
            })
        })
        .collect::<Vec<_>>();
    let data = serde_json::json!({
        "schema_version": 1,
        "generated_unix_seconds": now,
        "account": account,
        "model": model,
        "count": count,
        "busy": busy,
        "cleared": cleared,
    });
    let mut human = if busy {
        format!(
            "Quota is busy; no refusals were cleared for `{}`.\n",
            account.escape_debug()
        )
    } else if count == 0 {
        match model {
            Some(model) => format!(
                "No recorded refusals matched `{}` for model `{}`.\n",
                account.escape_debug(),
                model.escape_debug()
            ),
            None => format!(
                "No recorded refusals matched `{}`.\n",
                account.escape_debug()
            ),
        }
    } else {
        format!(
            "Cleared {count} recorded refusal{} for `{}`:\n",
            if count == 1 { "" } else { "s" },
            account.escape_debug()
        )
    };
    for entry in &removed {
        human.push_str(&format!(
            "  {} [{}] {} (source {})\n",
            entry.model.escape_debug(),
            entry.account.adapter,
            entry
                .pool
                .as_deref()
                .map_or_else(|| "any pool".into(), |pool| pool.escape_debug().to_string()),
            entry.source.as_str()
        ));
    }
    (data, human)
}

/// Retire refusals a fresh reading superseded. Uses the same rule as admission,
/// so a refusal that still holds is never removed. The caller holds the quota
/// lock.
struct ReadingClear<'a> {
    dir: &'a Directory,
    state: &'a Path,
    records: &'a mut Vec<AccountRecord>,
    policy: &'a provenant_records::policy::Policy,
    policies: &'a [QuotaPolicy],
}
impl ReadingClear<'_> {
    fn run(
        &mut self,
        adapter: &str,
        key: &str,
        now: i64,
    ) -> Result<Vec<RefusalClearing>, EdgeError> {
        let Some(index) = self
            .records
            .iter()
            .position(|r| r.account.adapter == adapter && r.account.account_key == key)
        else {
            return Ok(Vec::new());
        };
        let current = &self.records[index];
        let freshness = state_freshness(self.state);
        let admission = Admission {
            freshness: &freshness,
            policy: self.policy,
            policies: self.policies,
            now_unix_seconds: now,
            records: self.records,
            pools: &[],
        };
        let selected = current
            .refusals
            .iter()
            .map(|refusal| admission.refusal_cleared_by_reading(adapter, Some(current), refusal))
            .collect::<Result<Vec<_>, _>>()?;
        if !selected.iter().any(|clear| *clear) {
            return Ok(Vec::new());
        }
        let mut next = current.clone();
        let mut choices = selected.into_iter();
        let removed =
            provenant_quota::clear_refusals(&mut next, now, RefusalClearSource::Reading, |_| {
                choices.next().unwrap_or(false)
            })?;
        if removed.is_empty() {
            return Ok(removed);
        }
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or(QuotaError::NumberOutOfRange)?;
        let intent = UpdateIntent {
            account: next.account.clone(),
            expected: Some(current.clone()),
            replacement: Some(next),
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        };
        intent.check(Some(current))?;
        write_intent(self.dir, self.state, &intent, self.records)?;
        Ok(removed)
    }
}

/// `93.4% of 1200 input tokens`, or why there is no share.
pub(crate) fn cache_share(cache: &provenant_telemetry::CacheSummary) -> String {
    match cache.read_share_basis_points {
        Some(share) => format!(
            "{}.{}% of {} input tokens ({} records reported, {} did not)",
            share / 100,
            share % 100 / 10,
            cache.input_tokens,
            cache.reporting,
            cache.missing
        ),
        None => format!(
            "not reported ({} records reported, {} did not)",
            cache.reporting, cache.missing
        ),
    }
}

/// A bounded account or model readiness observation, rendered for people.
pub fn readiness_words(readiness: &ReadinessRead) -> String {
    let state = match readiness.state {
        provenant_quota::ReadinessState::Ready => "ready",
        provenant_quota::ReadinessState::Unavailable => "unavailable",
        provenant_quota::ReadinessState::Unknown => "unknown",
    };
    let reason_text = match readiness.reason {
        Some(provenant_quota::ReadinessReason::ProbedNoFigures) => {
            Some("probed, provider reports no figures".to_string())
        }
        Some(
            provenant_quota::ReadinessReason::CommandFailure
            | provenant_quota::ReadinessReason::ProbeTimeout,
        ) => Some("probed, failed".to_string()),
        Some(reason) => serde_json::to_value(reason)
            .ok()
            .and_then(|value| value.as_str().map(|text| text.replace('_', " "))),
        None => None,
    };
    let mut result = state.to_owned();
    if let Some(reason) = reason_text {
        result.push_str(&format!(" ({reason})"));
    }
    if let Some(scope) = &readiness.observed_scope {
        result.push_str(&format!("; scope {}", scope.route.as_text()));
    }
    if let Some(observed) = readiness.observed_unix_seconds {
        result.push_str(&format!("; observed {observed}"));
    }
    if let Some(expires) = readiness.expires_unix_seconds {
        result.push_str(&format!("; valid until {expires}"));
    }
    if let Some(evidence) = &readiness.evidence_ref {
        result.push_str(&format!("; source {}", evidence.escape_debug()));
    }
    if readiness.state == provenant_quota::ReadinessState::Unknown
        && (readiness.reason.is_none()
            || readiness.reason == Some(provenant_quota::ReadinessReason::NotProbed))
    {
        result.push_str("; run `provenant quota tick` to probe");
    }
    result
}

fn quota_human(report: &QuotaReport) -> String {
    quota_human_at(report, jiff::tz::TimeZone::system())
}

fn quota_human_at(report: &QuotaReport, time_zone: jiff::tz::TimeZone) -> String {
    let mut human = format!(
        "Quota: {}/{} current readings\n",
        report.coverage.known, report.coverage.total
    );
    if let Some(warning) = &report.display_icon_warning {
        human.push_str(&format!("Warning: {warning}\n"));
    }
    for row in &report.accounts {
        let status = serde_json::to_value(row.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into())
            .to_uppercase();
        let age = row
            .age_seconds
            .map_or_else(|| "unknown".into(), |age| format!("{age}s"));
        let reset = row
            .resets_at
            .as_deref()
            .and_then(|at| reset_label(at, report.generated_unix_seconds, &time_zone));
        human.push_str(&format!(
            "{} [{}]: {status}{}, age {age}",
            row.account.label,
            row.account.adapter,
            reset.map_or_else(String::new, |label| format!(
                " {label} (source: {})",
                refusal_reset_source(&row.account.adapter)
            ))
        ));
        if let Some(readiness) = &row.readiness {
            human.push_str(&format!(
                "; account readiness {}",
                readiness_words(readiness)
            ));
        }
        if let Some(login) = &row.login_expiry {
            match (
                login.state,
                login
                    .expires_unix_seconds
                    .and_then(|at| jiff::Timestamp::from_second(at).ok()),
            ) {
                (LoginExpiryState::Fresh, Some(expiry)) => {
                    human.push_str(&format!("; login expires {expiry}"))
                }
                (LoginExpiryState::Expiring, Some(expiry)) => {
                    human.push_str(&format!("; login expiring {expiry}"))
                }
                (LoginExpiryState::Expired, Some(expiry)) => {
                    human.push_str(&format!("; login expired {expiry}"))
                }
                _ => human.push_str("; login expiry unknown"),
            }
        }
        for refusal in displayed_refusals(row) {
            let name = refusal.model.escape_debug();
            let pool = refusal
                .pool
                .as_deref()
                .map(|pool| format!(" in pool {}", pool.escape_debug()))
                .unwrap_or_default();
            let reset = refusal
                .resets_at
                .as_deref()
                .and_then(|at| reset_label(at, report.generated_unix_seconds, &time_zone));
            human.push_str(&format!(
                "; recorded refusal for {name}{pool}{}",
                reset.map_or_else(String::new, |label| format!(
                    " {label} (source: {})",
                    refusal_reset_source(&row.account.adapter)
                ))
            ));
        }
        if let Some(snapshot) = &row.snapshot {
            if let Some(details) = &snapshot.details {
                if let Some(source) = &details.source {
                    human.push_str(&format!("; source: {}", source.escape_debug()));
                }
                if let Some(coverage) = &details.coverage {
                    human.push_str(&format!("; coverage: {}", coverage.escape_debug()));
                    if coverage == "partial" {
                        human.push_str(" (lower bound, this host only)");
                    }
                }
                if let Some(expiry) = details.calibration_expires_unix_seconds {
                    human.push_str(&format!("; dashboard calibration until {expiry}"));
                }
            }
            if row.error.is_some()
                || matches!(row.status, QuotaStatus::Stale | QuotaStatus::AuthRequired)
            {
                human.push_str(" (last known)");
            }
            for window in &snapshot.windows {
                human.push_str(&format!(
                    "; {} {}.{:02}% used",
                    window.pool.escape_debug(),
                    window.used_basis_points / 100,
                    window.used_basis_points % 100
                ));
            }
            if let Some(note) = shared_pool_exhaustions(snapshot) {
                human.push_str(&format!("; {note}"));
            }
        }
        if let Some(error) = row.error {
            let reason = serde_json::to_value(error)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".into());
            human.push_str(&format!("; refresh failed: {reason}"));
            if matches!(error, ProbeFailure::Auth | ProbeFailure::LoginExpired) {
                human.push_str(" (needs login in this identity)");
                if let Some(repair) = &row.repair {
                    human.push_str(&format!("; {repair}"));
                } else {
                    human.push_str("; account-specific login remedy unavailable");
                }
            } else if error == ProbeFailure::AccountMismatch {
                human.push_str(" (the signed-in account differs from the registered one)");
                if let Some(repair) = &row.repair {
                    human.push_str(&format!("; {repair}"));
                } else {
                    human.push_str("; account-specific login remedy unavailable");
                }
            } else if error == ProbeFailure::IsolatedKeychainUnavailable
                && let Some(repair) = &row.repair
            {
                human.push_str(&format!("; isolated keychain unavailable: {repair}"));
            }
        }
        if row.error.is_none() && row.status == QuotaStatus::AuthRequired {
            human.push_str("; ");
            human.push_str(
                row.repair
                    .as_deref()
                    .unwrap_or("account-specific login remedy unavailable"),
            );
        }
        if !(row.error.is_none() && row.status == QuotaStatus::AuthRequired)
            && !matches!(
                row.error,
                Some(
                    ProbeFailure::Auth
                        | ProbeFailure::LoginExpired
                        | ProbeFailure::AccountMismatch
                        | ProbeFailure::IsolatedKeychainUnavailable
                )
            )
            && row.login_expiry.as_ref().is_some_and(|view| {
                matches!(
                    view.state,
                    LoginExpiryState::Expiring | LoginExpiryState::Expired
                )
            })
            && let Some(repair) = &row.repair
        {
            human.push_str(&format!("; {repair}"));
        }
        for cooldown in &row.capacity_cooldowns {
            human.push_str(&format!(
                "; capacity cooldown {}: {}s remaining",
                cooldown.model.escape_debug(),
                cooldown.remaining_seconds
            ));
        }
        human.push('\n');
    }
    human.push_str(&format!("Report: {}\n", report.report_path));
    human
}

/// A refusal reset in the host's local time, with a weekday when it is not today.
fn reset_label(resets_at: &str, now: i64, time_zone: &jiff::tz::TimeZone) -> Option<String> {
    let reset = resets_at
        .parse::<jiff::Timestamp>()
        .ok()?
        .to_zoned(time_zone.clone());
    let today = jiff::Timestamp::from_second(now)
        .ok()?
        .to_zoned(time_zone.clone())
        .date();
    let format = if reset.date() == today {
        "%H:%M"
    } else {
        "%a %H:%M"
    };
    Some(format!("until {}", reset.strftime(format)))
}

fn refusal_reset_source(adapter: &str) -> &'static str {
    provenant_records::AdapterSpec::get(adapter)
        .map_or("provider reset", |spec| spec.quota.refusal_reset_source)
}

/// Avoid repeating the account-level free-pool expiry already printed beside its status.
fn displayed_refusals(row: &provenant_quota::AccountRow) -> Vec<&provenant_quota::RefusalRow> {
    let free_pool = row
        .resets_at
        .as_ref()
        .and_then(|_| provenant_records::AdapterSpec::get(&row.account.adapter))
        .and_then(|spec| spec.quota.free_pool);
    row.refusals
        .iter()
        .filter(|refusal| free_pool.is_none_or(|pool| refusal.pool.as_deref() != Some(pool)))
        .collect()
}
/// Per-pool peak use in first-seen order, grouping each window by the pool
/// prefix before its `.` separator.
fn pool_usage(snapshot: &provenant_quota::QuotaSnapshot) -> Vec<(&str, u64)> {
    let mut pools: Vec<(&str, u64)> = Vec::new();
    for window in &snapshot.windows {
        let pool = window
            .pool
            .split_once('.')
            .map_or(window.pool.as_str(), |(p, _)| p);
        match pools.iter_mut().find(|(name, _)| *name == pool) {
            Some((_, used)) => *used = (*used).max(window.used_basis_points),
            None => pools.push((pool, window.used_basis_points)),
        }
    }
    pools
}

/// Per-pool state for an account with more than one pool, for example
/// `gemini exhausted, claude 40%`. A pool is exhausted when any of its windows is.
fn pool_states(snapshot: &provenant_quota::QuotaSnapshot) -> Option<String> {
    let pools = pool_usage(snapshot);
    let partial = snapshot
        .details
        .as_ref()
        .is_some_and(|d| d.coverage.as_deref() == Some("partial"));
    (pools.len() > 1 || (partial && !pools.is_empty())).then(|| {
        pools
            .iter()
            .map(|(pool, used)| {
                if *used >= 10_000 {
                    format!("{} exhausted", pool.escape_debug())
                } else {
                    format!(
                        "{} {}{}%",
                        pool.escape_debug(),
                        if partial { ">=" } else { "" },
                        used / 100
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    })
}
/// The exhausted pools of a grouped adapter, for example
/// `claude pool exhausted (shared)`. Each pool of a grouped adapter is shared
/// by its own model family, so a spent pool refuses only those models and the
/// account itself stays available; the note names the pool instead of letting
/// the account read as wholly exhausted.
fn shared_pool_exhaustions(snapshot: &provenant_quota::QuotaSnapshot) -> Option<String> {
    let grouped = provenant_records::AdapterSpec::get(&snapshot.account.adapter)
        .is_some_and(|spec| spec.quota.grouped_pools);
    let pools = pool_usage(snapshot);
    if !grouped || pools.len() <= 1 {
        return None;
    }
    let exhausted: Vec<String> = pools
        .iter()
        .filter(|(_, used)| *used >= 10_000)
        .map(|(pool, _)| format!("{} pool exhausted (shared)", pool.escape_debug()))
        .collect();
    (!exhausted.is_empty()).then(|| exhausted.join(", "))
}
/// Counts by state, then the accounts that need attention, then the typed next
/// step that shows the rest.
fn quota_summary(
    report: &QuotaReport,
) -> (
    crate::Summary,
    Option<provenant_records::command_result::NextStep>,
) {
    quota_summary_at(report, jiff::tz::TimeZone::system())
}

fn quota_summary_at(
    report: &QuotaReport,
    time_zone: jiff::tz::TimeZone,
) -> (
    crate::Summary,
    Option<provenant_records::command_result::NextStep>,
) {
    let state = |row: &provenant_quota::AccountRow| {
        serde_json::to_value(row.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into())
    };
    let mut counts: Vec<(String, usize)> = Vec::new();
    for row in &report.accounts {
        let name = state(row);
        match counts.iter_mut().find(|(n, _)| *n == name) {
            Some((_, n)) => *n += 1,
            None => counts.push((name, 1)),
        }
    }
    let tally = crate::Summary::tally(
        &counts
            .iter()
            .map(|(n, c)| (n.as_str(), *c))
            .collect::<Vec<_>>(),
    );
    let mut rows: Vec<String> = report
        .display_icon_warning
        .iter()
        .map(|warning| format!("Warning: {warning}"))
        .collect();
    rows.extend(report.accounts.iter().map(|row| {
        let pools = row
            .snapshot
            .as_ref()
            .and_then(|snapshot| {
                shared_pool_exhaustions(snapshot).or_else(|| pool_states(snapshot))
            })
            .map_or_else(String::new, |pools| format!(" ({pools})"));
        let reset = row
            .resets_at
            .as_deref()
            .and_then(|at| reset_label(at, report.generated_unix_seconds, &time_zone));
        let refusals = displayed_refusals(row)
            .into_iter()
            .map(|refusal| {
                let name = refusal.model.escape_debug();
                let pool = refusal
                    .pool
                    .as_deref()
                    .map(|pool| format!(" in pool {}", pool.escape_debug()))
                    .unwrap_or_default();
                let reset = refusal
                    .resets_at
                    .as_deref()
                    .and_then(|at| reset_label(at, report.generated_unix_seconds, &time_zone));
                format!(
                    "recorded refusal for {name}{pool}{}",
                    reset.map_or_else(String::new, |label| format!(
                        " {label} (source: {})",
                        refusal_reset_source(&row.account.adapter)
                    ))
                )
            })
            .collect::<Vec<_>>();
        let refusals = if refusals.is_empty() {
            String::new()
        } else {
            format!(" ({})", refusals.join(", "))
        };
        format!(
            "{} [{}]: {}{}{}{}",
            row.account.label,
            row.account.adapter,
            state(row),
            pools,
            reset.map_or_else(String::new, |label| format!(
                " {label} (source: {})",
                refusal_reset_source(&row.account.adapter)
            )),
            refusals
        )
    }));
    let next = report
        .accounts
        .iter()
        .any(|row| !matches!(row.status, QuotaStatus::Available | QuotaStatus::CreditOnly))
        .then(|| {
            provenant_records::command_result::NextStep::from_command(
                "provenant quota tick",
                "refresh the current quota observations",
            )
        });
    (
        crate::Summary::new(
            format!(
                "quota {}/{} current{}{}",
                report.coverage.known,
                report.coverage.total,
                if tally.is_empty() { "" } else { ": " },
                tally
            ),
            rows,
        ),
        next,
    )
}
#[allow(
    clippy::disallowed_methods,
    reason = "quota command is a real-time boundary"
)]
pub fn run(
    command: Quota,
    globals: &crate::Globals,
    roots: &Roots,
    registry: &[provenant_providers::Registration],
    effects: &dyn QuotaEffects,
    publish: impl FnOnce(
        &CommandResult<Option<serde_json::Value>>,
    ) -> io::Result<provenant_records::AbsolutePath>,
) -> u8 {
    let name = match command {
        Quota::Show(_) => "quota show",
        Quota::History { .. } => "quota history",
        Quota::Clear { .. } => "quota clear",
        Quota::Display { .. } => "quota display",
        Quota::Tick { .. } => "quota tick",
    };
    let started = std::time::Instant::now();
    let mut summary = None;
    let mut next_steps: Vec<provenant_records::command_result::NextStep> = Vec::new();
    let result = match &command {
        Quota::History {
            account,
            since,
            until,
            limit,
        } => history_report(
            roots,
            &crate::quota_history::Query {
                account: account.clone(),
                since: since.map(|t| t.as_second()),
                until: until.map(|t| t.as_second()),
            },
            *limit,
        ),
        Quota::Clear { account, model } => (|| {
            let now = SystemClock::new()
                .wall_now()
                .map_err(|_| EdgeError::Time)?
                .as_timestamp()
                .as_second();
            clear_report(roots.state.as_path(), account, model.as_deref(), now)
        })(),
        _ => execute(&command, roots, registry, effects).and_then(|(report, probed)| {
            let mut human = quota_human(&report);
            let mut data = serde_json::to_value(&report)?;
            if let Some(changes) = model_discovery_for_tick(&command, probed, |adapter| {
                let config = crate::config_reads::read_for(roots, "quota")?;
                let enabled = config
                    .knobs
                    .get("quota.model_discovery")
                    .and_then(|value| value.value.as_bool())
                    .unwrap_or(true);
                let accounts = effects.accounts()?;
                let eligible: Vec<String> = registry
                    .iter()
                    .filter(|entry| {
                        let id = entry.adapter.id();
                        enabled
                            && entry.quota_source.is_some()
                            && provenant_records::AdapterSpec::get(id).is_some_and(|spec| {
                                spec.quota.probe != provenant_records::QuotaProbeKind::None
                            })
                            && adapter.adapter.as_deref().is_none_or(|filter| filter == id)
                            && accounts.iter().any(|account| account.adapter == id)
                    })
                    .map(|entry| entry.adapter.id().to_owned())
                    .collect();
                let budget =
                    std::time::Duration::from_secs(config.domains.quota.wall_budget_seconds)
                        .saturating_sub(started.elapsed())
                        .saturating_sub(std::time::Duration::from_secs(1));
                Ok(crate::model_discovery::refresh(
                    roots,
                    &eligible,
                    report.generated_unix_seconds,
                    budget,
                ))
            })? {
                for change in &changes {
                    human.push_str(&format!("{change}\n"));
                }
                data["model_discovery"] = serde_json::to_value(changes)?;
            }
            if matches!(command, Quota::Show(_)) {
                let (owner_summary, next) = quota_summary(&report);
                summary = Some(owner_summary);
                next_steps.extend(next);
            }
            Ok((data, human))
        }),
    };
    let (mut envelope, human) = match result {
        Ok((report, human)) => (
            CommandResult::new(name, Outcome::Ok, Some(report)).with_next(next_steps),
            human,
        ),
        Err(error) => {
            let status = match &error {
                EdgeError::Config(provenant_config::ConfigError::Read { .. }) => Outcome::Error,
                EdgeError::Adapter
                | EdgeError::Display(_)
                | EdgeError::MonthlyPacing(_)
                | EdgeError::Config(_)
                | EdgeError::Quota(
                    QuotaError::Invalid(_) | QuotaError::Record(_) | QuotaError::NumberOutOfRange,
                ) => Outcome::Invalid,
                EdgeError::Quota(
                    QuotaError::AllowanceExhausted
                    | QuotaError::Blocked(_)
                    | QuotaError::Refused(_)
                    | QuotaError::Disabled,
                ) => Outcome::Refused,
                EdgeError::Fs(FsError::Cancelled { .. }) => Outcome::Cancelled,
                _ => Outcome::Error,
            };
            let repair = match &error {
                EdgeError::Quota(
                    QuotaError::AllowanceExhausted
                    | QuotaError::Blocked(_)
                    | QuotaError::Refused(_)
                    | QuotaError::Disabled,
                ) => {
                    "Run `provenant quota show --json` to inspect the allowance; wait for the reset window or select another adapter with --adapter."
                }
                EdgeError::TooLarge => {
                    "Rerun with --adapter to reduce the quota report below 1 MiB."
                }
                EdgeError::HistoryTooLarge => {
                    "Rerun with --account, --since, --until or a lower --limit to reduce the history report."
                }
                EdgeError::Adapter => "Select a configured adapter with --adapter.",
                EdgeError::Config(provenant_config::ConfigError::Read { .. }) => {
                    "Correct the configuration file named in the error, then retry."
                }
                EdgeError::Fs(FsError::Cancelled { .. }) => {
                    "The operation was cancelled; retry when ready."
                }
                _ => "Inspect the reported error, resolve its cause, then retry the command.",
            };
            let mut result = CommandResult::new(name, status, None);
            result.error = Some(CommandError::new(
                "QUOTA",
                error.to_string(),
                None,
                vec![provenant_records::command_result::NextStep::condition(
                    repair,
                )],
            ));
            (result, String::new())
        }
    };
    let mode = globals.render_mode(
        &human,
        matches!(command, Quota::Show(_) | Quota::History { .. }),
        summary.as_ref(),
    );
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    let outcome =
        crate::render_command_result(&mut envelope, mode, publish, crate::OverflowPolicy::Proceed);
    outcome.map_or(3, |outcome| crate::exit_status(&outcome))
}

fn model_discovery_for_tick<T>(
    command: &Quota,
    probed: bool,
    refresh: impl FnOnce(&Filter) -> Result<T, EdgeError>,
) -> Result<Option<T>, EdgeError> {
    match command {
        Quota::Tick {
            adapter,
            trigger,
            power,
        } if !matches!(power, Power::Low) && (probed || !matches!(trigger, Trigger::Timer)) => {
            refresh(adapter).map(Some)
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_discovery_skips_idle_timer_ticks_and_keeps_explicit_refreshes() {
        let calls = std::cell::Cell::new(0);
        let timer = Quota::Tick {
            adapter: Filter { adapter: None },
            trigger: Trigger::Timer,
            power: Power::Ac,
        };
        let idle = model_discovery_for_tick(&timer, false, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(matches!(idle, Ok(None)));
        assert_eq!(calls.get(), 0, "idle timer must not spawn discovery");

        let due = model_discovery_for_tick(&timer, true, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(matches!(due, Ok(Some(()))));

        let manual = Quota::Tick {
            adapter: Filter { adapter: None },
            trigger: Trigger::Manual,
            power: Power::Ac,
        };
        let explicit = model_discovery_for_tick(&manual, false, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(matches!(explicit, Ok(Some(()))));
        assert_eq!(calls.get(), 2);
    }

    // Spec: docs/specs/routing.md#monthly-allowance-ledger
    #[test]
    fn local_login_tick_clears_published_provider_observations()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let mut inputs =
            provenant_core::RootInputs::new(home.clone(), temp.path().join("checkout"));
        inputs.state_dir = Some(temp.path().join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let root = private(roots.state.as_path())?;
        let directory = child(&root, OsStr::new("quota"))?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: "cursor".into(),
            account_key: "local".into(),
            label: "default".into(),
        };
        let now = SystemClock::new().unix_seconds();
        let mut observed = AccountRecord::empty(account.clone());
        observed.revision = 1;
        observed.allowance.record_launch("first", now, 600)?;
        observed.last_error = Some(ProbeFailure::Network);
        observed.failures = 1;
        observed.auth_state = Some(provenant_quota::AuthState {
            signed_in: Some(true),
            observed_unix_seconds: Some(now),
            ..Default::default()
        });
        let allowance = observed.allowance.clone();
        let mut records = Vec::new();
        write_intent(
            &directory,
            roots.state.as_path(),
            &UpdateIntent {
                account: account.clone(),
                expected: None,
                replacement: Some(observed),
                clear_provider_observations: false,
                readiness_probe_result: Some(Some(ReadinessReason::ProbeTimeout)),
                login_probe_expiry: Some((Some(now + 600), 300)),
            },
            &mut records,
        )?;
        let scope = ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: account.adapter.clone(),
            account_key: account.account_key.clone(),
            route: provenant_quota::ReadinessRoute::from_text("cursor/composer-2.5"),
        };
        assert_eq!(
            read_readiness(
                roots.state.as_path(),
                &scope,
                now,
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::ProbeTimeout)
        );
        let readiness_path = roots.state.as_path().join("readiness/local/cursor.json");
        let stale_readiness = std::fs::read(&readiness_path)?;
        let published: ReadinessFile = serde_json::from_slice(&stale_readiness)?;
        assert!(published.login.is_some());
        let effects = provenant_providers::quota_live::LiveQuota::new(
            &roots,
            &home,
            &provenant_providers::accounts::Settings::default(),
        )?;
        let tick = Quota::Tick {
            adapter: Filter { adapter: None },
            trigger: Trigger::Timer,
            power: Power::Ac,
        };
        for already_ledger_only in [false, true] {
            if already_ledger_only {
                // A prior failed derived publication must be repaired on the
                // next ordinary tick even when the account is already stripped.
                let dir = child(
                    &private(roots.state.as_path())?,
                    OsStr::new(READINESS_DIRECTORY),
                )?;
                let account_dir = child(&dir, OsStr::new("local"))?;
                durable(Directory::atomic_write_with_permissions(
                    &account_dir,
                    OsStr::new("cursor.json"),
                    ".readiness",
                    &stale_readiness,
                    0o600,
                    PublishMode::Replace,
                )?)?;
            }
            execute(&tick, &roots, provenant_providers::REGISTRY, &effects)?;
            let records = read_cache(&roots)?;
            let mut ledger_only = AccountRecord::empty(account.clone());
            ledger_only.revision = records[0].revision;
            ledger_only.allowance = allowance.clone();
            assert_eq!(records, vec![ledger_only]);
            assert!(!readiness_path.exists());
            assert_eq!(
                read_readiness(
                    roots.state.as_path(),
                    &scope,
                    now,
                    &provenant_quota::DEFAULT_FRESHNESS
                )
                .state,
                ReadinessState::Unknown
            );
        }
        Ok(())
    }

    // Spec: docs/specs/routing.md#monthly-allowance-ledger
    #[test]
    fn monthly_launch_reservation_persists_and_rechecks_shared_account_spend()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_records::{
            ResolvedRoute, RouteAlternatives, RouteConfidentiality, RouteEligibility,
            RouteReadiness,
        };
        let temp = tempfile::tempdir()?;
        let mut inputs =
            provenant_core::RootInputs::new(temp.path().join("home"), temp.path().join("checkout"));
        inputs.state_dir = Some(temp.path().join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let catalogue = provenant_routing::Catalogue::bundled()?;
        let config = provenant_routing::RoutingConfig::default();
        let policies = provenant_providers::scheduling_policies(
            &Settings::default(),
            provenant_providers::REGISTRY,
        );
        let now = provenant_core::WallTime::from_unix_seconds(100)?;
        let mut route = ResolvedRoute {
            selection_context: Default::default(),
            diagnostics: Default::default(),
            user_skills: true,
            access: Default::default(),
            extra: Default::default(),
            adapter: "cursor".into(),
            model: "composer-2.5".into(),
            effort: None,
            catalogue_revision: catalogue.revision().to_owned(),
            account_key: Some("work".into()),
            host: "fixture".into(),
            alternatives: RouteAlternatives::default(),
            exclusions: vec![],
            eligibility: RouteEligibility::Eligible,
            readiness: RouteReadiness::Ready {
                extra: Default::default(),
                availability_warning: None,
                availability_ref: "fixture".into(),
                expires_unix_seconds: 200,
            },
            confidentiality: RouteConfidentiality {
                extra: Default::default(),
                evidence_ref: "fixture".into(),
            },
            pool_selection: None,
        };
        let scope = AccountScope {
            extra: Default::default(),
            adapter: "cursor".into(),
            account_key: "work".into(),
            label: "Work".into(),
        };
        let mut record = AccountRecord::empty(scope.clone());
        record.revision = 1;
        record.snapshot = Some(QuotaSnapshot {
            extra: Default::default(),
            schema_version: 1,
            account: scope.clone(),
            revision: 1,
            status: QuotaStatus::Available,
            observed_unix_seconds: 80,
            source_ref: "fixture".into(),
            authority_ref: None,
            details: None,
            windows: vec![QuotaWindow {
                extra: Default::default(),
                pool: "billing_cycle".into(),
                window_seconds: Some(30 * 86400),
                resets_unix_seconds: Some(30 * 86400),
                used_basis_points: 900,
            }],
        });
        let root = private(roots.state.as_path())?;
        let directory = child(&root, OsStr::new("quota"))?;
        write_intent(
            &directory,
            roots.state.as_path(),
            &UpdateIntent {
                account: scope,
                expected: None,
                replacement: Some(record),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut vec![],
        )?;
        let reserve =
            |route: &ResolvedRoute, id: &str, config: &provenant_routing::RoutingConfig| {
                reserve_allowance_launch(&roots, route, id, config, &catalogue, &policies, now)
            };
        reserve(&route, "attempt-a", &config)?;
        reserve(&route, "attempt-a", &config)?; // Preparation replay.
        assert_eq!(read_cache(&roots)?[0].allowance.launches, 1);
        assert!(reserve(&route, "attempt-b", &config).is_err());
        route.model = "grok-4.7".into();
        assert!(reserve(&route, "attempt-c", &config).is_err()); // Same allowance across models.
        assert_eq!(read_cache(&roots)?[0].allowance.launches, 1);
        route.account_key = Some("other".into());
        // Missing cycle evidence does not refuse a registered account; debt is retained.
        reserve(&route, "attempt-d", &config)?;
        assert!(
            read_cache(&roots)?
                .iter()
                .any(|r| r.account.account_key == "other" && r.allowance.launches == 1)
        );
        route.account_key = Some("bypassed".into());
        let relaxed: provenant_routing::RoutingConfig =
            serde_json::from_value(serde_json::json!({
                "pacing":{"accounts":{"cursor/bypassed":{"monthly":{"enabled":false}}}}
            }))?;
        reserve(&route, "attempt-d", &relaxed)?;
        // Bypassed accounts never wait on a quota publication or book monthly debt.
        assert!(
            !read_cache(&roots)?
                .iter()
                .any(|r| r.account.account_key == "bypassed")
        );
        let held = directory.try_lock(OsStr::new("quota.lock"), LockMode::Exclusive)?;
        assert!(reserve(&route, "attempt-e", &relaxed)?.is_none());
        route.adapter = "codex".into();
        route.model = "gpt-6-luna".into();
        assert!(reserve(&route, "non-monthly", &config)?.is_none());
        route.adapter = "cursor".into();
        route.model = "composer-2.5".into();
        route.account_key = Some("local".into());
        let warning = reserve(&route, "contended", &config)?.expect("contention is advisory");
        assert!(warning.contains("deferred reservation"));
        let local = read_cache(&roots)?
            .into_iter()
            .find(|r| r.account.account_key == "local")
            .unwrap();
        assert_eq!(local.allowance.launches, 1);
        // The route composition must retain reservations before any provider snapshot.
        let observations =
            crate::route::quota_observations(&catalogue, &config, &[], &[local], &policies, &[])?;
        assert!(observations.iter().any(|q| q.allowance.launches == 1));
        drop(held);
        reserve(&route, "after-contention", &config)?;
        reserve(&route, "contended", &config)?; // Replaying the deferred ID cannot spend twice.
        let local = read_cache(&roots)?
            .into_iter()
            .find(|r| r.account.account_key == "local")
            .unwrap();
        assert_eq!(local.allowance.launches, 2);
        // Publication absorbed the receipt, so subsequent reads cannot duplicate it.
        assert_eq!(
            read_cache(&roots)?
                .into_iter()
                .find(|r| r.account.account_key == "local")
                .unwrap()
                .allowance
                .launches,
            2
        );
        Ok(())
    }

    // Spec: docs/specs/routing.md#monthly-allowance-ledger
    #[test]
    fn deferred_allowance_receipts_survive_journal_eviction_and_publication_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let directory = child(&root, OsStr::new("quota"))?;
        let scope = AccountScope {
            extra: Default::default(),
            adapter: "cursor".into(),
            account_key: "local".into(),
            label: "Local".into(),
        };
        deferred::record(&directory, &scope, "receipt-0", 100, 1)?;
        let pending = temp.path().join("quota/.allowance-pending/local");
        // Fixture writes seed a backlog beyond the bounded replay journal without
        // paying for thousands of per-file production durability barriers.
        for n in 1..4100 {
            let item = serde_json::json!({"account": scope, "launch": {"id":format!("receipt-{n}"), "unix_seconds":100+n,"cost_basis_points":1}});
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(pending.join(format!("cursor-receipt-{n}.json")))?
                .write_all(&serde_json::to_vec(&item)?)?;
        }
        let mut records = read_records(&directory)?;
        assert_eq!(records[0].allowance.launches, 4100);
        assert_eq!(records[0].allowance.receipt_launch_ids.len(), 4100);
        assert!(records[0].allowance.recent_launches.len() < 4100);
        // Simulate a crash after durable account replacement, before retiring receipts.
        let mut committed = records[0].clone();
        committed.revision = 1;
        assert!(
            !committed
                .allowance
                .recent_launches
                .iter()
                .any(|l| l.id == "receipt-0")
        );
        committed.allowance.record_launch("receipt-0", 5000, 1)?;
        assert_eq!(committed.allowance.launches, 4100); // Acked replays bypass the rolling horizon.
        committed.validate()?;
        let account = child(&directory, OsStr::new("local"))?;
        durable(account.atomic_write_with_permissions(
            OsStr::new("cursor.json"),
            ".quota",
            &serde_json::to_vec(&committed)?,
            0o600,
            PublishMode::Replace,
        )?)?;
        for _ in 0..2 {
            assert_eq!(read_records(&directory)?[0].allowance.launches, 4100);
        }
        records = read_records(&directory)?;
        let expected = records[0].clone();
        let mut next = expected.clone();
        next.revision += 1;
        write_intent(
            &directory,
            temp.path(),
            &UpdateIntent {
                account: scope,
                expected: Some(expected),
                replacement: Some(next),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        assert_eq!(std::fs::read_dir(pending)?.count(), 0);
        for _ in 0..2 {
            let current = read_records(&directory)?;
            assert_eq!(current[0].allowance.launches, 4100);
            assert!(current[0].allowance.receipt_launch_ids.is_empty());
        }
        Ok(())
    }

    // Spec: docs/specs/routing.md#unknown-never-means-ready
    #[test]
    fn probed_without_figures_does_not_prompt_another_probe() {
        let probed = ReadinessRead::unknown(ReadinessReason::ProbedNoFigures);
        let text = readiness_words(&probed);
        assert!(text.contains("probed, provider reports no figures"));
        assert!(!text.contains("quota tick"));
        assert!(
            readiness_words(&ReadinessRead::unknown(ReadinessReason::NotProbed))
                .contains("quota tick")
        );
    }

    #[test]
    fn a_busy_quota_ledger_is_skipped_without_waiting() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let path = temp.path().join("quota");
        std::fs::create_dir(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let directory = Directory::open_anchor(&path)?;
        let held = directory.try_lock(OsStr::new("quota.lock"), LockMode::Exclusive)?;
        assert!(try_quota_lock(&directory)?.is_none());
        drop(held);
        assert!(try_quota_lock(&directory)?.is_some());
        Ok(())
    }

    #[test]
    fn recorded_doctor_rows_use_the_same_login_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let mut inputs =
            provenant_core::RootInputs::new(temp.path().join("home"), temp.path().join("checkout"));
        inputs.state_dir = Some(temp.path().join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let root = private(roots.state.as_path())?;
        std::fs::write(
            roots.state.as_path().join("config.toml"),
            "schema_version = 1\n[domains.accounts.entries.work]\nadapter = 'claude'\nlabel = 'work'\nkey = 'key'\ndirectory = '/fixture/account'\n",
        )?;
        let dir = child(&root, OsStr::new("quota"))?;
        let now = SystemClock::new().unix_seconds();
        let account = AccountScope {
            extra: Default::default(),
            adapter: "claude".into(),
            account_key: "key".into(),
            label: "work".into(),
        };
        let mut record = AccountRecord::empty(account.clone());
        record.revision = 1;
        record.last_error = Some(ProbeFailure::LoginExpired);
        record.snapshot = Some(QuotaSnapshot {
            extra: Default::default(),
            schema_version: 1,
            account: account.clone(),
            revision: 1,
            status: QuotaStatus::Available,
            observed_unix_seconds: now - 100,
            source_ref: "fixture".into(),
            authority_ref: None,
            windows: vec![],
            details: None,
        });
        let intent = UpdateIntent {
            account,
            expected: None,
            replacement: Some(record),
            clear_provider_observations: false,
            readiness_probe_result: Some(Some(ReadinessReason::LoginExpired)),
            login_probe_expiry: Some((Some(now - 1), 300)),
        };
        write_intent(&dir, roots.state.as_path(), &intent, &mut Vec::new())?;
        let rows = recorded_login_rows(&roots).map_err(std::io::Error::other)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account.label, "work");
        assert_eq!(rows[0].error, Some(ProbeFailure::LoginExpired));
        assert_eq!(
            rows[0].login_expiry.as_ref().unwrap().state,
            LoginExpiryState::Expired
        );
        let read_at = SystemClock::new().unix_seconds();
        let readiness = read_readiness(
            roots.state.as_path(),
            &ReadinessScope {
                extra: Default::default(),
                host: LOCAL_HOST.into(),
                adapter: "claude".into(),
                account_key: "key".into(),
                route: provenant_quota::ReadinessRoute::from_text("claude/model"),
            },
            read_at,
            &provenant_quota::DEFAULT_FRESHNESS,
        );
        assert_eq!(readiness.reason, Some(ReadinessReason::LoginExpired));
        assert_eq!(rows[0].readiness.as_ref(), Some(&readiness));
        let settings = provenant_config::read_with_domains(&roots, &crate::domains::SECTIONS)?
            .domains
            .accounts;
        let model = provenant_routing::ModelId::parse("claude/model")?;
        let routes = crate::route::recorded_model_readiness(
            &settings,
            &model,
            &[],
            Some("key"),
            None,
            |scope| {
                read_readiness(
                    roots.state.as_path(),
                    scope,
                    read_at,
                    &provenant_quota::DEFAULT_FRESHNESS,
                )
            },
        );
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].observation, readiness);
        assert!(readiness_words(&readiness).contains("login expired"));
        assert!(readiness.observed_unix_seconds.is_some());
        assert!(matches!(
            readiness.project(),
            provenant_records::RouteReadiness::Unavailable {
                reason: provenant_records::RouteExclusionReason::LoginExpired,
                ..
            }
        ));
        assert_eq!(
            rows[0].snapshot.as_ref().unwrap().observed_unix_seconds,
            now - 100
        );
        assert!(
            rows[0]
                .repair
                .as_ref()
                .unwrap()
                .contains("CLAUDE_CONFIG_DIR='/fixture/account'")
        );
        Ok(())
    }

    #[test]
    fn login_repair_uses_registered_account_context_or_says_unavailable() {
        let mut entry: provenant_providers::accounts::Registration = serde_json::from_value(
            serde_json::json!({"adapter":"claude","label":"work","key":"key","directory":"/tmp/account's files"}),
        )
        .unwrap();
        assert_eq!(
            login_repair(Some(&entry)),
            "run `CLAUDE_CONFIG_DIR='/tmp/account'\\''s files' claude auth login` interactively"
        );
        let expired_repair = login_expired_repair(Some(&entry));
        assert!(expired_repair.starts_with(
            "try a short interactive session with `CLAUDE_CONFIG_DIR='/tmp/account'\\''s files' claude`"
        ));
        assert!(expired_repair.contains("if that does not refresh the login"));
        assert!(expired_repair.contains("claude auth login` interactively"));
        let diagnostic = login_diagnostic(
            Some(&entry),
            Some(100),
            &provenant_records::RouteExclusionReason::LoginExpired,
        );
        assert!(
            diagnostic.contains("work [claude]: login expired"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("1970-01-01T00:01:40Z"), "{diagnostic}");
        let mismatch = login_diagnostic(
            Some(&entry),
            Some(100),
            &provenant_records::RouteExclusionReason::AccountMismatch,
        );
        assert!(mismatch.contains("signed-in account differs from registration"));
        assert!(mismatch.contains("CLAUDE_CONFIG_DIR="));
        assert!(diagnostic.contains(&expired_repair), "{diagnostic}");
        let codex: provenant_providers::accounts::Registration = serde_json::from_value(
            serde_json::json!({"adapter":"codex","label":"work","key":"key","directory":"/tmp/codex"}),
        )
        .unwrap();
        assert_eq!(
            login_expired_repair(Some(&codex)),
            "run `CODEX_HOME='/tmp/codex' codex login` interactively"
        );
        let missing = login_diagnostic(
            None,
            None,
            &provenant_records::RouteExclusionReason::LoginExpired,
        );
        assert!(
            missing.contains("last successful observation unknown"),
            "{missing}"
        );
        assert!(missing.contains("remedy unavailable"), "{missing}");
        entry.directory = "/tmp/line\nbreak".into();
        assert!(login_repair(Some(&entry)).contains("unavailable"));
        entry.directory = "/tmp/`command`".into();
        assert!(login_repair(Some(&entry)).contains("unavailable"));
        entry.directory = "/tmp/account".into();
        entry.adapter = "unknown".into();
        assert!(login_repair(Some(&entry)).contains("unavailable"));
        assert!(login_repair(None).contains("unavailable"));
    }

    #[test]
    fn account_mismatch_names_the_repair_and_sign_out_keeps_login_text() {
        let entry: provenant_providers::accounts::Registration = serde_json::from_value(
            serde_json::json!({"adapter":"agy","label":"work","key":"key","directory":"/tmp/account"}),
        )
        .unwrap();
        let repair = login_repair(Some(&entry));
        assert!(repair.contains("HOME='/tmp/account' agy"), "{repair}");
        assert!(repair.contains("/login"), "{repair}");
        let human = |error| {
            let report = QuotaReport {
                schema_version: 1,
                generated_unix_seconds: 0,
                accounts: vec![AccountRow {
                    models: Vec::new(),
                    account: AccountScope {
                        extra: Default::default(),
                        adapter: "agy".into(),
                        account_key: "agy-google-abc".into(),
                        label: "work".into(),
                    },
                    readiness: None,
                    login_expiry: None,
                    auth_state: None,
                    snapshot: None,
                    status: QuotaStatus::AuthRequired,
                    resets_at: None,
                    refusals: vec![],
                    free_pool_refusal: false,
                    age_seconds: None,
                    next_due_unix_seconds: None,
                    refreshing: false,
                    error: Some(error),
                    repair: Some(repair.clone()),
                    capacity_cooldowns: vec![],
                    display: None,
                }],
                sources: vec![],
                coverage: Coverage { total: 1, known: 0 },
                refreshing_ids: vec![],
                next_due_unix_seconds: None,
                report_path: String::new(),
                display: Default::default(),
                display_icon_warning: None,
            };
            quota_human(&report)
        };
        let mismatch = human(ProbeFailure::AccountMismatch);
        assert!(mismatch.contains("account_mismatch"), "{mismatch}");
        assert!(mismatch.contains("differs"), "{mismatch}");
        assert!(!mismatch.contains("needs login"), "{mismatch}");
        assert!(mismatch.contains(&repair), "{mismatch}");
        let signed_out = human(ProbeFailure::Auth);
        assert!(signed_out.contains("needs login"), "{signed_out}");
        assert!(!signed_out.contains("differs"), "{signed_out}");
        assert!(signed_out.contains(&repair), "{signed_out}");
    }

    #[test]
    fn decorate_gives_generic_keychain_repair_without_a_matching_registration() {
        let row = |label: &str| AccountRow {
            models: Vec::new(),
            account: AccountScope {
                extra: Default::default(),
                adapter: "agy".into(),
                account_key: "agy-google-abc".into(),
                label: label.into(),
            },
            readiness: None,
            login_expiry: None,
            auth_state: None,
            snapshot: None,
            status: QuotaStatus::KeychainUnavailable,
            resets_at: None,
            refusals: vec![],
            free_pool_refusal: false,
            age_seconds: None,
            next_due_unix_seconds: None,
            refreshing: false,
            error: Some(ProbeFailure::IsolatedKeychainUnavailable),
            repair: None,
            capacity_cooldowns: vec![],
            display: None,
        };
        let mut report = QuotaReport {
            schema_version: 1,
            generated_unix_seconds: 0,
            accounts: vec![row("legacy")],
            sources: vec![],
            coverage: Coverage { total: 1, known: 0 },
            refreshing_ids: vec![],
            next_due_unix_seconds: None,
            report_path: String::new(),
            display: Default::default(),
            display_icon_warning: None,
        };
        decorate(
            &mut report,
            &provenant_providers::accounts::Settings::default(),
            &Display::default(),
        );
        let repair = report.accounts[0].repair.as_deref().expect("repair text");
        assert!(repair.contains("isolated keychain"), "{repair}");
        assert!(repair.contains("--directory ~ legacy"), "{repair}");
        assert!(repair.contains("docs/runbooks/providers.md"), "{repair}");
    }

    #[test]
    fn isolated_keychain_status_names_expected_path_and_repair() {
        let report = QuotaReport {
            schema_version: 1,
            generated_unix_seconds: 0,
            accounts: vec![AccountRow {
                models: Vec::new(),
                account: AccountScope { extra: Default::default(),
                    adapter: "agy".into(),
                    account_key: "agy-google-abc".into(),
                    label: "legacy".into(),
                },
                readiness: None,
                login_expiry: None,
                    auth_state: None,
                snapshot: None,
                status: QuotaStatus::KeychainUnavailable,
                resets_at: None,
                refusals: vec![],
                free_pool_refusal: false,
                age_seconds: None,
                next_due_unix_seconds: None,
                refreshing: false,
                error: Some(ProbeFailure::IsolatedKeychainUnavailable),
                repair: Some("expected /tmp/.gemini/Library/Keychains/login.keychain-db; re-register with `provenant accounts register --adapter agy --directory ~ legacy`".into()),
                capacity_cooldowns: vec![],
                display: None,
            }],
            sources: vec![],
            coverage: Coverage { total: 1, known: 0 },
            refreshing_ids: vec![],
            next_due_unix_seconds: None,
            report_path: String::new(),
            display: Default::default(),
            display_icon_warning: None,
        };
        let human = quota_human(&report);
        assert!(human.contains("KEYCHAIN_UNAVAILABLE"), "{human}");
        assert!(
            human.contains("/tmp/.gemini/Library/Keychains/login.keychain-db"),
            "{human}"
        );
        assert!(human.contains("--directory ~ legacy"), "{human}");
    }

    #[test]
    fn quota_summary_bounds_rows_and_counts_omitted_accounts() {
        let row = |status| AccountRow {
            models: Vec::new(),
            account: AccountScope {
                extra: Default::default(),
                adapter: "test".into(),
                account_key: "key".into(),
                label: format!("{status:?}"),
            },
            readiness: None,
            login_expiry: None,
            auth_state: None,
            snapshot: None,
            status,
            resets_at: None,
            refusals: vec![],
            free_pool_refusal: false,
            age_seconds: None,
            next_due_unix_seconds: None,
            refreshing: false,
            error: None,
            repair: None,
            capacity_cooldowns: vec![],
            display: None,
        };
        let mut report = QuotaReport {
            schema_version: 1,
            generated_unix_seconds: 0,
            accounts: vec![
                row(QuotaStatus::Available),
                row(QuotaStatus::CreditOnly),
                row(QuotaStatus::Exhausted),
            ],
            sources: vec![],
            coverage: Coverage { total: 3, known: 3 },
            refreshing_ids: vec![],
            next_due_unix_seconds: None,
            report_path: String::new(),
            display: Default::default(),
            display_icon_warning: Some("warning".into()),
        };
        let (summary, next) = quota_summary(&report);
        assert_eq!(summary.lines.len(), 5); // headline, warning, and all three accounts
        assert!(
            summary
                .lines
                .iter()
                .any(|line| line.contains("Available [test]: available"))
        );
        assert!(
            summary
                .lines
                .iter()
                .any(|line| line.contains("CreditOnly [test]: credit_only"))
        );
        assert!(
            summary
                .lines
                .iter()
                .any(|line| line.contains("Exhausted [test]: exhausted"))
        );
        assert_eq!(summary.omitted, 0);
        assert_eq!(
            next.expect("an exhausted account recommends a typed next step")
                .argv,
            ["provenant", "quota", "tick"]
        );
        for _ in 0..14 {
            report.accounts.push(row(QuotaStatus::Stale));
        }
        report.coverage.total = report.accounts.len().try_into().unwrap();
        let (summary, next) = quota_summary(&report);
        assert_eq!(summary.lines.len(), 1 + crate::limits::SUMMARY_ROWS);
        assert_eq!(summary.omitted, 18 - crate::limits::SUMMARY_ROWS);
        assert!(summary.lines[0].contains("quota 3/17"));
        assert_eq!(
            next.expect("a stale account recommends a typed next step")
                .argv,
            ["provenant", "quota", "tick"]
        );
    }

    #[test]
    fn quota_reset_output_uses_local_time_and_does_not_invent_missing_expiries() {
        let zone = jiff::tz::TimeZone::get("Australia/Brisbane").unwrap();
        let second = |value: &str| value.parse::<jiff::Timestamp>().unwrap().as_second();
        let row = |label: &str, resets_at: Option<&str>| AccountRow {
            models: Vec::new(),
            account: AccountScope {
                extra: Default::default(),
                adapter: "opencode".into(),
                account_key: label.into(),
                label: label.into(),
            },
            readiness: None,
            login_expiry: None,
            auth_state: None,
            snapshot: None,
            status: QuotaStatus::Exhausted,
            resets_at: resets_at.map(str::to_owned),
            refusals: vec![],
            free_pool_refusal: label == "unknown" || resets_at.is_some(),
            age_seconds: Some(0),
            next_due_unix_seconds: None,
            refreshing: false,
            error: None,
            repair: None,
            capacity_cooldowns: vec![],
            display: None,
        };
        let report = |now, resets_at| QuotaReport {
            schema_version: 1,
            generated_unix_seconds: second(now),
            accounts: vec![row("zen", resets_at), row("unknown", None)],
            sources: vec![],
            coverage: Coverage { total: 2, known: 2 },
            refreshing_ids: vec![],
            next_due_unix_seconds: None,
            report_path: String::new(),
            display: Default::default(),
            display_icon_warning: None,
        };

        let today = report("2026-11-02T00:00:00Z", Some("2026-11-02T00:11:00Z"));
        let human = quota_human_at(&today, zone.clone());
        assert!(
            human.contains("zen [opencode]: EXHAUSTED until 10:11 (source: provider retry-after)"),
            "{human}"
        );
        assert!(
            human.contains("unknown [opencode]: EXHAUSTED, age"),
            "{human}"
        );
        assert!(
            !human.contains("unknown [opencode]: EXHAUSTED until"),
            "{human}"
        );
        let (compact, _) = quota_summary_at(&today, zone.clone());
        assert!(
            compact.lines.iter().any(|line| line
                == "zen [opencode]: exhausted until 10:11 (source: provider retry-after)")
        );
        assert!(
            compact
                .lines
                .iter()
                .any(|line| line == "unknown [opencode]: exhausted")
        );
        assert_eq!(
            serde_json::to_value(&today).unwrap()["accounts"][0]["resets_at"],
            "2026-11-02T00:11:00Z"
        );

        let mut failed = today.clone();
        let row = &mut failed.accounts[0];
        row.error = Some(ProbeFailure::Auth);
        row.snapshot = Some(QuotaSnapshot {
            extra: Default::default(),
            schema_version: 1,
            account: row.account.clone(),
            revision: 0,
            status: QuotaStatus::Exhausted,
            observed_unix_seconds: second("2026-11-01T23:00:00Z"),
            source_ref: "fixture".into(),
            authority_ref: None,
            windows: vec![],
            details: None,
        });
        let failed_human = quota_human_at(&failed, zone.clone());
        assert!(failed_human.contains("zen [opencode]: EXHAUSTED"));
        assert!(failed_human.contains("(last known)"));
        assert!(failed_human.contains("refresh failed: auth"));

        let mut scoped = today.clone();
        scoped.accounts[1].status = QuotaStatus::Available;
        scoped.accounts[1].free_pool_refusal = false;
        scoped.accounts[1].refusals = vec![provenant_quota::RefusalRow {
            model: "opencode/beam-pro".into(),
            pool: Some("opencode-go".into()),
            resets_at: Some("2026-11-02T00:11:00Z".into()),
        }];
        let human = quota_human_at(&scoped, zone.clone());
        assert!(
            human
                .contains("recorded refusal for opencode/beam-pro in pool opencode-go until 10:11 (source: provider retry-after)"),
            "{human}"
        );
        let (compact, _) = quota_summary_at(&scoped, zone.clone());
        assert!(compact.lines.iter().any(|line| {
            line == "unknown [opencode]: available (recorded refusal for opencode/beam-pro in pool opencode-go until 10:11 (source: provider retry-after))"
        }));
        assert_eq!(
            serde_json::to_value(&scoped).unwrap()["accounts"][1]["refusals"][0]["resets_at"],
            "2026-11-02T00:11:00Z"
        );

        let tomorrow = report("2026-11-02T10:00:00Z", Some("2026-11-03T00:11:00Z"));
        assert!(
            quota_human_at(&tomorrow, zone).contains("zen [opencode]: EXHAUSTED until Tue 10:11")
        );
    }

    #[test]
    fn history_size_error_names_its_limit_and_filters() {
        let message = EdgeError::HistoryTooLarge.to_string();
        assert!(message.contains("16 MiB"));
        assert!(message.contains("--limit"));
        assert!(!message.contains("--adapter"));
    }

    #[test]
    fn summary_reports_per_pool_state_when_only_one_pool_is_spent()
    -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = |windows: serde_json::Value| -> Result<_, serde_json::Error> {
            serde_json::from_value::<provenant_quota::QuotaSnapshot>(serde_json::json!({
                "schema_version": 1,
                "account": {"adapter": "agy", "account_key": "k", "label": "agy"},
                "revision": 1, "status": "available", "observed_unix_seconds": 1,
                "source_ref": "t", "authority_ref": null, "windows": windows,
            }))
        };
        let window = |pool: &str, used: u64| serde_json::json!({"pool": pool, "used_basis_points": used, "resets_unix_seconds": null});
        let mixed = snapshot(serde_json::json!([
            window("gemini.weekly", 10_000),
            window("gemini.5h", 500),
            window("claude.weekly", 4_000),
        ]))?;
        assert_eq!(
            pool_states(&mixed).as_deref(),
            Some("gemini exhausted, claude 40%")
        );
        let single = snapshot(serde_json::json!([window("weekly", 10_000)]))?;
        assert_eq!(pool_states(&single), None);
        Ok(())
    }

    #[test]
    fn account_line_names_the_exhausted_shared_pool_without_exhausting_the_account()
    -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = |adapter: &str,
                        status: &str,
                        windows: serde_json::Value|
         -> Result<_, serde_json::Error> {
            serde_json::from_value::<provenant_quota::QuotaSnapshot>(serde_json::json!({
                "schema_version": 1,
                "account": {"adapter": adapter, "account_key": "k", "label": "agy"},
                "revision": 1, "status": status, "observed_unix_seconds": 1,
                "source_ref": "t", "authority_ref": null, "windows": windows,
            }))
        };
        let window = |pool: &str, used: u64| serde_json::json!({"pool": pool, "used_basis_points": used, "resets_unix_seconds": null});
        // The reported registration: the gemini windows have headroom while
        // the shared Claude pool is spent.
        let mixed = snapshot(
            "agy",
            "available",
            serde_json::json!([
                window("gemini.weekly", 2_256),
                window("gemini.5h", 1_701),
                window("claude.weekly", 10_000),
            ]),
        )?;
        assert_eq!(
            shared_pool_exhaustions(&mixed).as_deref(),
            Some("claude pool exhausted (shared)")
        );
        let spent = snapshot(
            "agy",
            "exhausted",
            serde_json::json!([
                window("gemini.weekly", 10_000),
                window("claude.weekly", 10_000),
            ]),
        )?;
        assert_eq!(
            shared_pool_exhaustions(&spent).as_deref(),
            Some("gemini pool exhausted (shared), claude pool exhausted (shared)")
        );
        // A single pool is the account status's own business; ungrouped
        // adapters have no shared pools to name.
        let single = snapshot(
            "agy",
            "exhausted",
            serde_json::json!([window("claude.weekly", 10_000)]),
        )?;
        assert_eq!(shared_pool_exhaustions(&single), None);
        let ungrouped = snapshot(
            "claude",
            "exhausted",
            serde_json::json!([window("weekly", 10_000)]),
        )?;
        assert_eq!(shared_pool_exhaustions(&ungrouped), None);
        let row = |snapshot, status| AccountRow {
            account: AccountScope {
                extra: Default::default(),
                adapter: "agy".into(),
                account_key: "k".into(),
                label: "agy".into(),
            },
            readiness: None,
            login_expiry: None,
            auth_state: None,
            snapshot,
            status,
            resets_at: None,
            refusals: vec![],
            models: Vec::new(),
            free_pool_refusal: false,
            age_seconds: Some(7),
            next_due_unix_seconds: None,
            refreshing: false,
            error: None,
            repair: None,
            capacity_cooldowns: vec![],
            display: None,
        };
        let report = QuotaReport {
            schema_version: 1,
            generated_unix_seconds: 0,
            accounts: vec![row(Some(mixed), QuotaStatus::Available)],
            sources: vec![],
            coverage: Coverage { total: 1, known: 1 },
            refreshing_ids: vec![],
            next_due_unix_seconds: None,
            report_path: String::new(),
            display: Default::default(),
            display_icon_warning: None,
        };
        let human = quota_human(&report);
        assert!(human.contains("agy [agy]: AVAILABLE"), "{human}");
        assert!(
            human.contains("; claude pool exhausted (shared)"),
            "{human}"
        );
        assert!(!human.contains("EXHAUSTED"), "{human}");
        let (summary, _) = quota_summary(&report);
        assert!(
            summary
                .lines
                .iter()
                .any(|line| line == "agy [agy]: available (claude pool exhausted (shared))"),
            "{summary:?}"
        );
        let report = QuotaReport {
            accounts: vec![row(Some(spent), QuotaStatus::Exhausted)],
            ..report
        };
        let human = quota_human(&report);
        assert!(
            human.contains("; gemini pool exhausted (shared), claude pool exhausted (shared)"),
            "{human}"
        );
        let (summary, _) = quota_summary(&report);
        assert!(summary.lines.iter().any(|line| line == "agy [agy]: exhausted (gemini pool exhausted (shared), claude pool exhausted (shared))"), "{summary:?}");
        Ok(())
    }

    #[test]
    fn quota_record_commit_bumps_generation() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: "codex".into(),
            account_key: "work".into(),
            label: "work".into(),
        };
        let mut record = AccountRecord::empty(account.clone());
        record.revision = 1;
        write_intent(
            &dir,
            temp.path(),
            &UpdateIntent {
                account,
                expected: None,
                replacement: Some(record),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut Vec::new(),
        )?;
        assert_eq!(provenant_os::changes::read(temp.path())?.quota, Some(1));
        Ok(())
    }

    #[test]
    fn credential_metadata_registry_preserves_watched_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("account");
        let cases: &[(&str, &[&str])] = &[
            ("claude", &[".credentials.json", "settings.json"]),
            ("codex", &["auth.json", "config.toml"]),
            (
                "cursor",
                &[
                    "state.vscdb",
                    "state.vscdb-wal",
                    "state.vscdb-shm",
                    "cli-config.json",
                ],
            ),
            (
                "agy",
                &[
                    "state.vscdb",
                    "state.vscdb-wal",
                    "Library/Keychains/login.keychain-db",
                ],
            ),
            (
                "opencode",
                &[
                    "auth.json",
                    "opencode.db",
                    "opencode.db-wal",
                    "opencode.json",
                ],
            ),
            ("unknown", &[]),
        ];
        for (adapter, files) in cases {
            let registration = serde_json::from_value(serde_json::json!({
                "adapter": adapter, "label": "fixture", "key": "fixture", "directory": directory,
            }))?;
            let mut expected = vec![directory.clone()];
            expected.extend(files.iter().map(|file| directory.join(file)));
            if *adapter == "claude" {
                expected.push(directory.with_extension("json"));
                if cfg!(target_os = "macos") {
                    expected.push(temp.path().join("Library/Keychains/login.keychain-db"));
                }
            }
            let observed = credential_metadata(&registration, Some(temp.path())).unwrap();
            assert_eq!(
                observed
                    .into_iter()
                    .map(|metadata| metadata.path)
                    .collect::<Vec<_>>(),
                expected,
                "{adapter}"
            );
        }
        Ok(())
    }

    #[test]
    fn agy_credential_metadata_watches_the_isolated_keychain()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("agy-second");
        let registration = serde_json::from_value(serde_json::json!({
            "adapter": "agy", "label": "second", "key": "agy-fixture", "directory": directory,
        }))?;
        let keychain = directory.join("Library/Keychains/login.keychain-db");
        let watched = credential_metadata(&registration, None).unwrap();
        assert!(
            watched
                .iter()
                .any(|m| m.path == keychain && m.stat.is_none())
        );
        std::fs::create_dir_all(keychain.parent().unwrap())?;
        std::fs::write(&keychain, b"first")?;
        let created = credential_metadata(&registration, None).unwrap();
        assert_ne!(watched, created);
        std::fs::write(&keychain, b"second login")?;
        assert_ne!(created, credential_metadata(&registration, None).unwrap());
        Ok(())
    }

    #[test]
    fn credential_change_on_panel_or_wake_retries_once_without_reading_contents()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let profile = temp.path().join("codex-profile");
        std::fs::create_dir(&profile)?;
        let registration = serde_json::from_value(serde_json::json!({
            "adapter": "codex", "label": "work", "key": "work", "directory": profile,
        }))?;
        let mut entries = provenant_providers::accounts::Settings {
            entries: [("codex-work".into(), registration)].into(),
            ..Default::default()
        };
        let account = AccountScope {
            extra: Default::default(),
            adapter: "codex".into(),
            account_key: "work".into(),
            label: "work".into(),
        };
        let policies = [QuotaPolicy {
            adapter: "codex",
            timer_seconds: 300,
            panel_seconds: 120,
            probe_seconds: 10,
            low_power: true,
            solo: false,
        }];
        let mut record = AccountRecord::empty(account.clone());
        record.revision = 1;
        record.last_attempt_unix_seconds = Some(100);
        record.last_error = Some(ProbeFailure::Auth);
        record.failures = 1;
        record.backoff_until_unix_seconds = Some(1000);
        record.credential_metadata =
            credential_metadata(&entries.entries["codex-work"], None).unwrap();
        let mut records = Vec::new();
        write_intent(
            &dir,
            temp.path(),
            &UpdateIntent {
                account: account.clone(),
                expected: None,
                replacement: Some(record),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        let detected = [Detection {
            adapter: "codex".into(),
            accounts: Some(vec![account.clone()]),
            status: QuotaStatus::Available,
        }];
        let tick = QuotaTick {
            adapter: None,
            trigger: schedule::Trigger::Panel,
            power: schedule::Power::Ac,
        };
        refresh_auth_metadata(
            &dir,
            temp.path(),
            &mut records,
            &entries,
            &detected,
            &tick,
            None,
        )?;
        assert!(
            schedule::plan_tick(&policies, &records, &detected, &tick, 110)?
                .batches
                .is_empty()
        );

        // This is deliberately invalid credential data, unreadable by a normal
        // user. Stat observes creation without parsing or opening the file.
        let credential = profile.join("auth.json");
        std::fs::write(&credential, b"fake credential contents are never parsed")?;
        std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o000))?;
        refresh_auth_metadata(
            &dir,
            temp.path(),
            &mut records,
            &entries,
            &detected,
            &tick,
            None,
        )?;
        assert_eq!(
            schedule::plan_tick(&policies, &records, &detected, &tick, 110)?.batches,
            vec![vec![account.clone()]]
        );
        assert!(read_records(&dir)?[0].auth_retry_pending);
        let reserved = schedule::reserve(
            &policies,
            Some(&records[0]),
            &account,
            110,
            "fake",
            provenant_quota::schedule::Due {
                trigger: tick.trigger,
                power: tick.power,
            },
            &provenant_quota::DEFAULT_FRESHNESS,
        )?
        .replacement
        .unwrap();
        write_intent(
            &dir,
            temp.path(),
            &UpdateIntent {
                account: account.clone(),
                expected: Some(records[0].clone()),
                replacement: Some(reserved.clone()),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        let failed = schedule::complete(&reserved, "fake", 112, Err(ProbeFailure::Auth), None)?
            .replacement
            .unwrap();
        write_intent(
            &dir,
            temp.path(),
            &UpdateIntent {
                account: account.clone(),
                expected: Some(records[0].clone()),
                replacement: Some(failed),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        refresh_auth_metadata(
            &dir,
            temp.path(),
            &mut records,
            &entries,
            &detected,
            &tick,
            None,
        )?;
        assert!(
            schedule::plan_tick(&policies, &records, &detected, &tick, 113)?
                .batches
                .is_empty()
        );

        // Profile selection changes also bypass auth backoff on wake.
        let second_profile = temp.path().join("second-profile");
        std::fs::create_dir(&second_profile)?;
        entries.entries.get_mut("codex-work").unwrap().directory = second_profile;
        let wake = QuotaTick {
            trigger: schedule::Trigger::Wake,
            ..tick
        };
        refresh_auth_metadata(
            &dir,
            temp.path(),
            &mut records,
            &entries,
            &detected,
            &wake,
            None,
        )?;
        assert_eq!(
            schedule::plan_tick(&policies, &records, &detected, &wake, 114)?.batches,
            vec![vec![account]]
        );
        Ok(())
    }

    #[test]
    fn successful_lane_clears_only_its_auth_and_supersedes_a_probe()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let mut records = Vec::new();
        for key in ["first", "second", "mismatch"] {
            let account = AccountScope {
                extra: Default::default(),
                adapter: "claude".into(),
                account_key: key.into(),
                label: key.into(),
            };
            let mut record = AccountRecord::empty(account.clone());
            record.revision = 1;
            record.last_attempt_unix_seconds = Some(100);
            record.last_error = Some(if key == "mismatch" {
                ProbeFailure::AccountMismatch
            } else {
                ProbeFailure::Auth
            });
            record.failures = 1;
            record.claim = Some(RefreshClaim {
                extra: Default::default(),
                token: "old".into(),
                deadline_unix_seconds: 155,
            });
            write_intent(
                &dir,
                temp.path(),
                &UpdateIntent {
                    account,
                    expected: None,
                    replacement: Some(record),
                    clear_provider_observations: false,
                    readiness_probe_result: None,
                    login_probe_expiry: None,
                },
                &mut records,
            )?;
        }
        let report = schedule::report(
            schedule::ReportInputs {
                pools: &|_, _| Vec::new(),
                policies: &[],
                records: &records,
                detections: &[],
                policy: &provenant_records::policy::Policy::default(),
                freshness: &provenant_quota::DEFAULT_FRESHNESS,
                readiness: &[],
            },
            &QuotaQuery { adapter: None },
            110,
            temp.path()
                .join("quota/report.json")
                .to_string_lossy()
                .into_owned(),
        )?;
        let bytes = serde_json::to_vec(&report)?;
        durable(provenant_os::fs::Directory::atomic_write_with_permissions(
            &dir,
            OsStr::new("report.json"),
            ".report",
            &bytes,
            0o600,
            PublishMode::Replace,
        )?)?;
        let route = provenant_records::run::RouteRecord {
            selection_context: Default::default(),
            host_native: None,
            effort_warning: None,
            availability_warning: None,
            extra: Default::default(),
            provider: Some("claude".into()),
            model: None,
            effort: None,
            account_label: Some("first".into()),
            account_key: Some("first".into()),
            source: None,
            pool_selection: None,
            ..Default::default()
        };
        persist_provider_success(temp.path(), &route, 120)?;
        let mut mismatch_route = route.clone();
        mismatch_route.account_key = Some("mismatch".into());
        mismatch_route.account_label = Some("mismatch".into());
        persist_provider_success(temp.path(), &mismatch_route, 120)?;
        let found = read_records(&dir)?;
        let first = found
            .iter()
            .find(|r| r.account.account_key == "first")
            .unwrap();
        let second = found
            .iter()
            .find(|r| r.account.account_key == "second")
            .unwrap();
        assert_eq!(first.auth_verified_unix_seconds, Some(120));
        assert_eq!(first.last_error, None);
        assert!(first.claim.is_none());
        assert!(schedule::complete(first, "old", 121, Err(ProbeFailure::Auth), None).is_err());
        assert_eq!(second.last_error, Some(ProbeFailure::Auth));
        let mismatch = found
            .iter()
            .find(|r| r.account.account_key == "mismatch")
            .unwrap();
        assert_eq!(mismatch.last_error, Some(ProbeFailure::AccountMismatch));
        assert_eq!(mismatch.auth_verified_unix_seconds, None);
        assert!(mismatch.claim.is_some());
        let report: QuotaReport =
            serde_json::from_slice(&std::fs::read(temp.path().join("quota/report.json"))?)?;
        assert_eq!(
            report
                .accounts
                .iter()
                .find(|r| r.account.account_key == "first")
                .unwrap()
                .status,
            QuotaStatus::Unknown
        );
        assert_eq!(
            report
                .accounts
                .iter()
                .find(|r| r.account.account_key == "second")
                .unwrap()
                .status,
            QuotaStatus::AuthRequired
        );
        Ok(())
    }

    // Spec: docs/specs/routing.md#unknown-never-means-ready
    #[test]
    fn a_successful_run_clears_only_its_route_refusal_with_source_run()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let mut records = Vec::new();
        let account = AccountScope {
            extra: Default::default(),
            adapter: "claude".into(),
            account_key: "key".into(),
            label: "work".into(),
        };
        let refusal = |model: &str| Refusal {
            extra: Default::default(),
            account: account.clone(),
            model: model.into(),
            pool: None,
            observed_unix_seconds: 100,
            resets_unix_seconds: Some(600),
        };
        let mut record = AccountRecord::empty(account.clone());
        record.revision = 1;
        record.refusals = vec![refusal("one"), refusal("two")];
        // A plan-wide refusal is not cleared by one successful model.
        let mut account_wide = refusal("one");
        account_wide.pool = Some(ACCOUNT_ROUTE.into());
        record.refusals.push(account_wide);
        write_intent(
            &dir,
            temp.path(),
            &UpdateIntent {
                account: account.clone(),
                expected: None,
                replacement: Some(record),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        let route = provenant_records::run::RouteRecord {
            provider: Some("claude".into()),
            model: Some("claude/one".into()),
            account_label: Some("work".into()),
            account_key: Some("key".into()),
            ..Default::default()
        };
        persist_provider_success(temp.path(), &route, 120)?;
        let found = read_records(&dir)?;
        let found = found
            .iter()
            .find(|r| r.account.account_key == "key")
            .unwrap();
        assert_eq!(found.refusals.len(), 2);
        assert_eq!(found.refusals[0].model, "two");
        assert_eq!(found.refusals[1].pool.as_deref(), Some(ACCOUNT_ROUTE));
        assert_eq!(found.cleared_refusals.len(), 1);
        assert_eq!(found.cleared_refusals[0].model, "one");
        assert_eq!(found.cleared_refusals[0].source, RefusalClearSource::Run);
        assert_eq!(found.cleared_refusals[0].cleared_unix_seconds, 120);

        // A login probe proves only authentication; nothing else is cleared.
        persist_login_probe_success(temp.path(), &route, 130)?;
        let found = read_records(&dir)?;
        let found = found
            .iter()
            .find(|r| r.account.account_key == "key")
            .unwrap();
        assert_eq!(found.refusals.len(), 2);
        assert_eq!(found.cleared_refusals.len(), 1);
        Ok(())
    }

    #[test]
    fn a_successful_free_launch_clears_its_pool_refusal_with_observed_success()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let spec = provenant_records::ADAPTER_SPECS
            .iter()
            .find(|spec| spec.quota.free_pool.is_some())
            .ok_or("free pool adapter")?;
        let pool = spec.quota.free_pool.expect("pool").to_owned();
        let catalogue = provenant_routing::Catalogue::bundled()?;
        let free = catalogue
            .models()
            .iter()
            .find(|entry| entry.free && entry.model.adapter() == spec.identity.name)
            .ok_or("free model")?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: spec.identity.name.into(),
            account_key: "key".into(),
            label: "zen".into(),
        };
        let refusal = |model: &str, pool: Option<&str>| Refusal {
            extra: Default::default(),
            account: account.clone(),
            model: model.into(),
            pool: pool.map(str::to_owned),
            observed_unix_seconds: 100,
            resets_unix_seconds: Some(900),
        };
        let mut record = AccountRecord::empty(account.clone());
        record.revision = 1;
        record.refusals = vec![
            refusal("free-model", Some(&pool)),
            refusal("other-model", None),
        ];
        write_intent(
            &dir,
            temp.path(),
            &UpdateIntent {
                account: account.clone(),
                expected: None,
                replacement: Some(record),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut Vec::new(),
        )?;
        let route = provenant_records::run::RouteRecord {
            provider: Some(spec.identity.name.into()),
            model: Some(free.model.as_str().to_owned()),
            account_label: Some("zen".into()),
            account_key: Some("key".into()),
            ..Default::default()
        };
        persist_provider_success(temp.path(), &route, 120)?;
        let found = read_records(&dir)?;
        let found = found
            .iter()
            .find(|r| r.account.account_key == "key")
            .ok_or("account record")?;
        assert_eq!(found.refusals.len(), 1);
        assert_eq!(found.refusals[0].model, "other-model");
        assert_eq!(found.cleared_refusals.len(), 1);
        assert_eq!(
            found.cleared_refusals[0].source,
            RefusalClearSource::ObservedSuccess
        );
        assert_eq!(
            found.cleared_refusals[0].pool.as_deref(),
            Some(pool.as_str())
        );
        assert_eq!(found.cleared_refusals[0].cleared_unix_seconds, 120);

        // A paid success on the same account is not evidence the free pool
        // recovered: a fresh free-pool refusal stays until a free run clears it.
        let paid = catalogue
            .models()
            .iter()
            .find(|entry| !entry.free && entry.model.adapter() == spec.identity.name)
            .ok_or("paid model")?;
        persist_provider_refusal(temp.path(), &route, Some(&pool), 200, Some(1000))?;
        persist_provider_success(
            temp.path(),
            &provenant_records::run::RouteRecord {
                model: Some(paid.model.as_str().to_owned()),
                ..route
            },
            250,
        )?;
        let found = read_records(&dir)?;
        let found = found
            .iter()
            .find(|r| r.account.account_key == "key")
            .ok_or("account record")?;
        // The paid run clears neither refusal: the fresh free-pool refusal
        // stays live with its provider reset, and the unrelated model-scoped
        // refusal from the first half is still held. Only a free-model success
        // may clear the pool's refusal.
        let live_pool = found
            .refusals
            .iter()
            .find(|refusal| refusal.pool.as_deref() == Some(pool.as_str()))
            .ok_or("live free-pool refusal")?;
        assert_eq!(live_pool.observed_unix_seconds, 200);
        assert_eq!(live_pool.resets_unix_seconds, Some(1000));
        assert!(
            found
                .refusals
                .iter()
                .any(|refusal| refusal.model == "other-model" && refusal.pool.is_none())
        );
        assert_eq!(found.cleared_refusals.len(), 1);
        Ok(())
    }

    // Spec: docs/specs/routing.md#unknown-never-means-ready
    #[test]
    fn a_fresh_reading_clears_a_model_refusal_with_source_reading()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: "claude".into(),
            account_key: "key".into(),
            label: "work".into(),
        };
        let mut record = AccountRecord::empty(account.clone());
        record.revision = 1;
        record.refusals = vec![Refusal {
            extra: Default::default(),
            account: account.clone(),
            model: "one".into(),
            pool: None,
            observed_unix_seconds: 100,
            resets_unix_seconds: Some(600),
        }];
        record.snapshot = Some(QuotaSnapshot {
            extra: Default::default(),
            schema_version: 1,
            account: account.clone(),
            revision: 1,
            status: QuotaStatus::Unknown,
            observed_unix_seconds: 110,
            source_ref: "fixture".into(),
            authority_ref: None,
            details: None,
            windows: vec![QuotaWindow {
                extra: Default::default(),
                window_seconds: None,
                pool: "primary".into(),
                used_basis_points: 1000,
                resets_unix_seconds: Some(600),
            }],
        });
        let intent = UpdateIntent {
            account: account.clone(),
            expected: None,
            replacement: Some(record),
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        };
        let mut records = Vec::new();
        write_intent(&dir, temp.path(), &intent, &mut records)?;
        let policy = provenant_records::policy::Policy::default();
        let policies = [QuotaPolicy {
            adapter: "claude",
            timer_seconds: 300,
            panel_seconds: 120,
            probe_seconds: 14,
            low_power: true,
            solo: false,
        }];
        let removed = ReadingClear {
            dir: &dir,
            state: temp.path(),
            records: &mut records,
            policy: &policy,
            policies: &policies,
        }
        .run("claude", "key", 120)?;
        assert_eq!(removed.len(), 1);
        let cleared = read_records(&dir)?;
        let cleared = cleared
            .iter()
            .find(|r| r.account.account_key == "key")
            .unwrap();
        assert!(cleared.refusals.is_empty());
        assert_eq!(cleared.cleared_refusals.len(), 1);
        assert_eq!(
            cleared.cleared_refusals[0].source,
            RefusalClearSource::Reading
        );
        Ok(())
    }

    // Spec: docs/specs/routing.md#unknown-never-means-ready
    #[test]
    fn newest_pool_refusal_replaces_longer_reset_and_stale_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let route = |model: &str| provenant_records::run::RouteRecord {
            provider: Some("opencode".into()),
            model: Some(format!("opencode/{model}")),
            account_key: Some("key".into()),
            account_label: Some("zen".into()),
            ..Default::default()
        };
        let pool = Some("opencode-free");
        persist_provider_refusal(temp.path(), &route("first"), pool, 100, Some(900))?;
        persist_provider_refusal(temp.path(), &route("second"), pool, 200, Some(400))?;
        persist_provider_refusal_once(temp.path(), &route("first"), pool, 100, Some(900), true)?;
        let records = read_cache_at(temp.path())?;
        assert_eq!(records[0].refusals.len(), 1);
        assert_eq!(records[0].refusals[0].model, "second");
        assert_eq!(records[0].refusals[0].resets_unix_seconds, Some(400));
        Ok(())
    }

    #[test]
    fn manual_clear_survives_settlement_replay_until_new_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let route = provenant_records::run::RouteRecord {
            provider: Some("opencode".into()),
            model: Some("opencode/first".into()),
            account_key: Some("key".into()),
            account_label: Some("zen".into()),
            ..Default::default()
        };
        let pool = Some("opencode-free");
        persist_provider_refusal(temp.path(), &route, pool, 100, Some(900))?;
        assert_eq!(clear_report(temp.path(), "zen", None, 150)?.0["count"], 1);
        persist_provider_refusal_once(temp.path(), &route, pool, 100, Some(900), true)?;
        assert!(read_cache_at(temp.path())?[0].refusals.is_empty());
        persist_provider_refusal(temp.path(), &route, pool, 200, Some(400))?;
        let records = read_cache_at(temp.path())?;
        assert_eq!(records[0].refusals[0].resets_unix_seconds, Some(400));
        Ok(())
    }

    #[test]
    fn quota_clear_removes_recorded_refusals_and_reports_what_it_cleared()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let mut records = Vec::new();
        let write = |records: &mut Vec<AccountRecord>, key: &str, models: &[&str]| {
            let account = AccountScope {
                extra: Default::default(),
                adapter: "claude".into(),
                account_key: key.into(),
                label: if key == "key" {
                    "work".into()
                } else {
                    "elsewhere".into()
                },
            };
            let mut record = AccountRecord::empty(account.clone());
            record.revision = 1;
            record.refusals = models
                .iter()
                .map(|model| Refusal {
                    extra: Default::default(),
                    account: account.clone(),
                    model: (*model).into(),
                    pool: None,
                    observed_unix_seconds: 100,
                    resets_unix_seconds: Some(600),
                })
                .collect();
            write_intent(
                &dir,
                temp.path(),
                &UpdateIntent {
                    account,
                    expected: None,
                    replacement: Some(record),
                    clear_provider_observations: false,
                    readiness_probe_result: None,
                    login_probe_expiry: None,
                },
                records,
            )
        };
        write(&mut records, "key", &["one", "two"])?;
        write(&mut records, "other", &["one"])?;

        let (data, human) = clear_report(temp.path(), "work", Some("claude/one"), 120)?;
        assert_eq!(data["count"], 1);
        assert_eq!(data["cleared"][0]["model"], "one");
        assert_eq!(data["cleared"][0]["source"], "manual");
        assert!(human.contains("claude/one") || human.contains("one"));
        assert!(human.contains("manual"));
        let found = read_records(&dir)?;
        let selected = found
            .iter()
            .find(|r| r.account.account_key == "key")
            .unwrap();
        assert_eq!(selected.refusals.len(), 1);
        assert_eq!(selected.refusals[0].model, "two");
        assert_eq!(selected.cleared_refusals.len(), 1);
        assert_eq!(
            selected.cleared_refusals[0].source,
            RefusalClearSource::Manual
        );
        let untouched = found
            .iter()
            .find(|r| r.account.account_key == "other")
            .unwrap();
        assert_eq!(untouched.refusals.len(), 1);

        let (data, human) = clear_report(temp.path(), "key", Some("absent"), 130)?;
        assert_eq!(data["count"], 0);
        assert!(human.contains("No recorded refusals matched"));
        let (data, _) = clear_report(temp.path(), "key", None, 140)?;
        assert_eq!(data["count"], 1);
        let found = read_records(&dir)?;
        let selected = found
            .iter()
            .find(|r| r.account.account_key == "key")
            .unwrap();
        assert!(selected.refusals.is_empty());
        assert_eq!(selected.cleared_refusals.len(), 2);
        Ok(())
    }

    // Spec: docs/specs/routing.md#unknown-never-means-ready
    #[test]
    fn preparation_login_failure_is_account_wide_and_survives_independent_dispatch_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: "claude".into(),
            account_key: "go".into(),
            label: "go".into(),
        };
        persist_preparation_login_failure(temp.path(), &account, ReadinessReason::SignedOut, 100)?;
        let scope = ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: "claude".into(),
            account_key: "go".into(),
            route: provenant_quota::ReadinessRoute::from_text("claude/another-model"),
        };
        for now in [101, 1000] {
            assert_eq!(
                read_readiness(
                    temp.path(),
                    &scope,
                    now,
                    &provenant_quota::DEFAULT_FRESHNESS
                )
                .reason,
                Some(ReadinessReason::SignedOut)
            );
            assert_eq!(
                read_readiness_after_probe(
                    temp.path(),
                    &scope,
                    now,
                    None,
                    &provenant_quota::DEFAULT_FRESHNESS
                )
                .state,
                ReadinessState::Unavailable
            );
        }
        for at in [100, 1001] {
            assert_eq!(
                read_readiness_after_probe(
                    temp.path(),
                    &scope,
                    1000,
                    Some(LoginEvidence::Unverified(at)),
                    &provenant_quota::DEFAULT_FRESHNESS,
                )
                .reason,
                Some(ReadinessReason::SignedOut)
            );
        }
        assert_eq!(
            read_readiness_after_probe(
                temp.path(),
                &scope,
                1000,
                Some(LoginEvidence::Unverified(999)),
                &provenant_quota::DEFAULT_FRESHNESS,
            )
            .reason,
            Some(ReadinessReason::NotProbed)
        );
        let route = provenant_records::run::RouteRecord {
            provider: Some(account.adapter.clone()),
            account_key: Some(account.account_key.clone()),
            account_label: Some(account.label.clone()),
            ..Default::default()
        };
        persist_provider_success(temp.path(), &route, 1001)?;
        assert_eq!(
            read_readiness(
                temp.path(),
                &scope,
                1001,
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::SignedOut)
        );
        persist_login_probe_success(temp.path(), &route, 1001)?;
        assert_eq!(
            read_readiness(
                temp.path(),
                &scope,
                1001,
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::ProbedNoFigures)
        );
        // Publishing a failure during quota I/O keeps the in-flight probe claim.
        let directory = Directory::open_anchor(&temp.path().join("quota"))?;
        let mut records = read_records(&directory)?;
        let current = records[0].clone();
        let policies = provenant_providers::quota_policies(provenant_providers::REGISTRY);
        let intent = schedule::reserve(
            &policies,
            Some(&current),
            &account,
            1002,
            "live-probe",
            provenant_quota::schedule::Due {
                trigger: schedule::Trigger::Manual,
                power: schedule::Power::Ac,
            },
            &provenant_quota::DEFAULT_FRESHNESS,
        )?;
        write_intent_at(&directory, temp.path(), &intent, &mut records, 1002)?;
        persist_preparation_login_failure(
            temp.path(),
            &account,
            ReadinessReason::LoginExpired,
            1003,
        )?;
        let records = read_records(&directory)?;
        assert_eq!(
            records[0].claim.as_ref().map(|claim| claim.token.as_str()),
            Some("live-probe")
        );
        assert_eq!(
            read_readiness(
                temp.path(),
                &scope,
                1003,
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::LoginExpired)
        );
        // A healthy probe started before the new failure cannot clear it,
        // even when its result is published after the failure.
        persist_login_probe_success(temp.path(), &route, 1002)?;
        let records = read_records(&directory)?;
        assert_eq!(records[0].last_error, Some(ProbeFailure::LoginExpired));
        assert_eq!(
            records[0].claim.as_ref().map(|claim| claim.token.as_str()),
            Some("live-probe")
        );
        assert_eq!(
            read_readiness(
                temp.path(),
                &scope,
                1004,
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::LoginExpired)
        );
        // A newer reservation retaining an old auth error is not a newer
        // failure. Valid recovery clears readiness and preserves that probe.
        let current = records[0].clone();
        let intent = schedule::reserve(
            &policies,
            Some(&current),
            &account,
            2000,
            "newer-probe",
            provenant_quota::schedule::Due {
                trigger: schedule::Trigger::Manual,
                power: schedule::Power::Ac,
            },
            &provenant_quota::DEFAULT_FRESHNESS,
        )?;
        let mut records = records;
        write_intent_at(&directory, temp.path(), &intent, &mut records, 2000)?;
        persist_login_probe_success(temp.path(), &route, 1999)?;
        let records = read_records(&directory)?;
        assert_eq!(records[0].last_error, None);
        assert_eq!(
            records[0].claim.as_ref().map(|claim| claim.token.as_str()),
            Some("newer-probe")
        );
        assert_eq!(
            read_readiness(
                temp.path(),
                &scope,
                2001,
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::ProbedNoFigures)
        );
        Ok(())
    }

    #[test]
    fn healthy_account_probe_supersedes_only_older_auth_readiness()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let directory = state.join("readiness/key");
        std::fs::create_dir_all(&directory)?;
        for path in [
            state,
            state.join("readiness").as_path(),
            directory.as_path(),
        ] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        let scope = ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: "codex".into(),
            account_key: "key".into(),
            route: provenant_quota::ReadinessRoute::from_text("codex/model"),
        };
        let mut file = ReadinessFile::default();
        let mut account = AccountRecord::empty(provenant_quota::AccountScope {
            extra: Default::default(),
            adapter: "codex".into(),
            account_key: "key".into(),
            label: "work".into(),
        });
        account.backoff_until_unix_seconds = Some(500);
        file.sync_probe_result(
            &account,
            LOCAL_HOST,
            100,
            300,
            Some(ReadinessReason::SignedOut),
            &provenant_quota::DEFAULT_FRESHNESS,
        )?;
        let path = directory.join("codex.json");
        std::fs::write(&path, serde_json::to_vec(&file)?)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        assert_eq!(
            read_readiness(state, &scope, 150, &provenant_quota::DEFAULT_FRESHNESS).reason,
            Some(ReadinessReason::SignedOut)
        );
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Verified(120)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::NotProbed)
        );
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Verified(90)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::SignedOut)
        );
        Ok(())
    }

    #[test]
    fn login_expiry_metadata_does_not_create_readiness_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let dir = state.join("readiness/go");
        std::fs::create_dir_all(&dir)?;
        for path in [state, state.join("readiness").as_path(), dir.as_path()] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        let scope = ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: "opencode".into(),
            account_key: "go".into(),
            route: provenant_quota::ReadinessRoute::from_text("opencode/model"),
        };
        let account = AccountRecord::empty(provenant_quota::AccountScope {
            extra: Default::default(),
            adapter: "opencode".into(),
            account_key: "go".into(),
            label: "go".into(),
        });
        let path = dir.join("opencode.json");
        let write = |file: &ReadinessFile| -> Result<(), Box<dyn std::error::Error>> {
            std::fs::write(&path, serde_json::to_vec(file)?)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        };
        let mut file = ReadinessFile::default();
        file.sync_probe_result(
            &account,
            LOCAL_HOST,
            100,
            300,
            Some(ReadinessReason::SignedOut),
            &provenant_quota::DEFAULT_FRESHNESS,
        )?;
        write(&file)?;
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Unverified(120)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::NotProbed)
        );
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Unverified(90)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::SignedOut)
        );
        file = ReadinessFile::default();
        file.login = Some(provenant_quota::LoginObservation {
            extra: Default::default(),
            scope: ReadinessScope {
                route: provenant_quota::ReadinessRoute::Account,
                ..scope.clone()
            },
            observed_unix_seconds: 100,
            valid_until_unix_seconds: 400,
            expires_unix_seconds: Some(120),
        });
        write(&file)?;
        // Login expiry is display metadata, not route readiness evidence.
        let expiry_only = read_readiness(state, &scope, 150, &provenant_quota::DEFAULT_FRESHNESS);
        assert_eq!(expiry_only.reason, Some(ReadinessReason::NotProbed));
        assert!(expiry_only.observed_scope.is_none());
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Unverified(120)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::NotProbed)
        );
        let older_probe = read_readiness_after_probe(
            state,
            &scope,
            150,
            Some(LoginEvidence::Unverified(90)),
            &provenant_quota::DEFAULT_FRESHNESS,
        );
        assert_eq!(older_probe.reason, Some(ReadinessReason::NotProbed));
        assert!(older_probe.observed_scope.is_none());
        file.login = None;
        file.sync_probe_result(
            &account,
            LOCAL_HOST,
            100,
            300,
            Some(ReadinessReason::AccountMismatch),
            &provenant_quota::DEFAULT_FRESHNESS,
        )?;
        write(&file)?;
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Unverified(120)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::AccountMismatch)
        );
        file = ReadinessFile::default();
        file.sync_probe_result(
            &account,
            LOCAL_HOST,
            100,
            300,
            Some(ReadinessReason::ProviderRefusal),
            &provenant_quota::DEFAULT_FRESHNESS,
        )?;
        write(&file)?;
        assert_eq!(
            read_readiness_after_probe(
                state,
                &scope,
                150,
                Some(LoginEvidence::Unverified(120)),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::ProviderRefusal)
        );
        Ok(())
    }

    #[test]
    fn display_icon_resolves_against_registered_accounts() -> Result<(), Box<dyn std::error::Error>>
    {
        let accounts = serde_json::from_value(serde_json::json!({
            "entries": {"codex-work": {
                "adapter": "codex", "label": "work", "key": "opaque", "directory": "/work"
            }}
        }))?;
        // No rows are shown, as when an adapter filter excludes the icon account.
        let mut report = schedule::report(
            schedule::ReportInputs {
                pools: &|_, _| Vec::new(),
                policies: &[],
                records: &[],
                detections: &[],
                policy: &provenant_records::policy::Policy::default(),
                freshness: &provenant_quota::DEFAULT_FRESHNESS,
                readiness: &[],
            },
            &QuotaQuery { adapter: None },
            0,
            "/report.json".into(),
        )?;
        for (icon, expected) in [
            ("codex-removed", MOST_CONSTRAINED),
            ("codex-work", "codex-work"),
            (MOST_CONSTRAINED, MOST_CONSTRAINED),
        ] {
            let display = Display {
                headline: Headline::Weekly,
                icon: icon.into(),
            };
            decorate(&mut report, &accounts, &display);
            assert_eq!(report.display.icon, expected);
            assert_eq!(report.display.headline, Headline::Weekly);
            assert_eq!(display.icon, icon);
            let json = serde_json::to_value(&report)?;
            if icon == "codex-removed" {
                assert_eq!(
                    json["display_icon_warning"],
                    "display.icon names unregistered account 'codex-removed'; using most_constrained"
                );
            } else {
                assert!(json.get("display_icon_warning").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn refusal_publishes_scoped_readiness_outside_quota_and_fresh_evidence_clears_it()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let state = temp.path();
        let now = SystemClock::new().unix_seconds();
        let scope = |adapter: &str, key: &str, route: &str| ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: adapter.into(),
            account_key: key.into(),
            route: provenant_quota::ReadinessRoute::from_text(route),
        };
        let pool = scope("claude", "key", "pool");
        // No file reads as unknown, never ready.
        assert_eq!(
            read_readiness(state, &pool, now, &provenant_quota::DEFAULT_FRESHNESS),
            ReadinessRead::absent()
        );

        let refuse = |pool: Option<&str>, model: &str| {
            persist_provider_refusal(
                state,
                &provenant_records::run::RouteRecord {
                    provider: Some("claude".into()),
                    model: Some(model.into()),
                    account_key: Some("key".into()),
                    account_label: Some("work".into()),
                    ..Default::default()
                },
                pool,
                now - 100,
                Some(now + 600),
            )
        };
        refuse(Some("pool"), "claude/one")?;
        refuse(None, "claude/two")?;
        let held = read_readiness(state, &pool, now, &provenant_quota::DEFAULT_FRESHNESS);
        assert_eq!(held.state, ReadinessState::Unavailable);
        assert_eq!(held.reason, Some(ReadinessReason::ProviderRefusal));
        assert_eq!(held.reset_unix_seconds, Some(now + 600));
        // The pool refusal covers its pool, the model refusal only its model,
        // and neither covers another pool or another account.
        let state_of = |s: &ReadinessScope| {
            read_readiness(state, s, now, &provenant_quota::DEFAULT_FRESHNESS).state
        };
        assert_eq!(
            state_of(&scope("claude", "key", "claude/two")),
            ReadinessState::Unavailable
        );
        assert_eq!(
            state_of(&scope("claude", "key", "claude/one")),
            ReadinessState::Unknown
        );
        assert_eq!(
            state_of(&scope("claude", "key", "other")),
            ReadinessState::Unknown
        );
        assert_eq!(
            state_of(&scope("claude", "second", "pool")),
            ReadinessState::Unknown
        );
        // Readiness is its own tree: quota/ keeps only the account snapshot.
        let account_dir = state.join("quota").join("key");
        assert_eq!(std::fs::read_dir(&account_dir)?.count(), 1);
        assert!(state.join("readiness/key/claude.json").is_file());
        assert_eq!(read_cache_at(state)?.len(), 1);
        // A reset time passing does not turn the refusal into ready.
        assert_eq!(
            read_readiness(state, &pool, now + 600, &provenant_quota::DEFAULT_FRESHNESS).state,
            ReadinessState::Unknown
        );

        // A fresh reading with headroom in the pool clears that refusal only.
        let mut records = read_cache_at(state)?;
        let current = records[0].clone();
        let mut next = current.clone();
        next.revision += 1;
        next.snapshot = Some(QuotaSnapshot {
            extra: Default::default(),
            schema_version: 1,
            account: next.account.clone(),
            revision: 0,
            status: QuotaStatus::Available,
            observed_unix_seconds: now - 10,
            source_ref: "fixture".into(),
            authority_ref: None,
            details: None,
            windows: vec![QuotaWindow {
                extra: Default::default(),
                pool: "pool".into(),
                window_seconds: None,
                used_basis_points: 1000,
                resets_unix_seconds: None,
            }],
        });
        let dir = child(&private(state)?, OsStr::new("quota"))?;
        let account = current.account.clone();
        write_intent(
            &dir,
            state,
            &UpdateIntent {
                account,
                expected: Some(current),
                replacement: Some(next),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        // Every reported window shows headroom, so the model-scoped refusal
        // without a pool clears too (docs/specs/routing.md, #3450).
        assert_eq!(state_of(&pool), ReadinessState::Unknown);
        assert_eq!(
            state_of(&scope("claude", "key", "claude/two")),
            ReadinessState::Unknown
        );
        // Forgetting the account removes its readiness file.
        let drop = UpdateIntent {
            account: records[0].account.clone(),
            expected: Some(records[0].clone()),
            replacement: None,
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        };
        write_intent(&dir, state, &drop, &mut records)?;
        assert!(!state.join("readiness/key").exists());
        Ok(())
    }

    #[test]
    fn registration_replaces_a_failed_reading_with_a_fresh_probe()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Effects {
            failure: Option<ProbeFailure>,
        }
        impl QuotaEffects for Effects {
            fn accounts(&self) -> Result<Vec<AccountScope>, QuotaError> {
                Ok(vec![AccountScope {
                    extra: Default::default(),
                    adapter: "codex".into(),
                    account_key: "key".into(),
                    label: "fixture".into(),
                }])
            }
            fn capture(
                &self,
                _: &QuotaProbePlan,
                _: Option<&AccountRecord>,
            ) -> Result<ProbeCapture, ProbeFailure> {
                if let Some(failure) = self.failure {
                    return Err(failure);
                }
                Ok(ProbeCapture {
                    stdout: include_bytes!(
                        "../../providers/src/quota/fixtures/codex-app-server.json"
                    )
                    .to_vec(),
                    stderr: vec![],
                    exit_code: Some(0),
                    overflowed: false,
                })
            }
        }
        let account = AccountScope {
            extra: Default::default(),
            adapter: "codex".into(),
            account_key: "key".into(),
            label: "fixture".into(),
        };
        // A rate limit keeps its window on a manual tick, and a repaired
        // keychain is the issue's case; registration re-probes both.
        for failure in [
            ProbeFailure::IsolatedKeychainUnavailable,
            ProbeFailure::RateLimited,
        ] {
            let temp = tempfile::tempdir()?;
            let mut inputs = provenant_core::RootInputs::new(
                temp.path().join("home"),
                temp.path().join("checkout"),
            );
            inputs.state_dir = Some(temp.path().join("state"));
            let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
            let tick = Quota::Tick {
                adapter: Filter {
                    adapter: Some("codex".into()),
                },
                trigger: Trigger::Manual,
                power: Power::Ac,
            };
            let (failed, _) = execute(
                &tick,
                &roots,
                provenant_providers::REGISTRY,
                &Effects {
                    failure: Some(failure),
                },
            )?;
            assert_eq!(failed.accounts[0].error, Some(failure));
            let registered = probe_registered(
                &roots,
                provenant_providers::REGISTRY,
                &Effects { failure: None },
                &account,
            )?;
            let row = &registered.accounts[0];
            assert_eq!(row.error, None, "{failure:?}");
            assert_ne!(row.status, QuotaStatus::KeychainUnavailable);
            assert!(row.snapshot.is_some());
            assert!(!read_cache(&roots)?[0].auth_retry_pending);
        }
        Ok(())
    }

    #[test]
    fn execute_publishes_probe_outcomes_as_readiness() -> Result<(), Box<dyn std::error::Error>> {
        struct Effects {
            failure: Option<ProbeFailure>,
            malformed: bool,
            expiry: Option<i64>,
        }
        impl QuotaEffects for Effects {
            fn accounts(&self) -> Result<Vec<AccountScope>, QuotaError> {
                Ok(vec![AccountScope {
                    extra: Default::default(),
                    adapter: "codex".into(),
                    account_key: "key".into(),
                    label: "fixture".into(),
                }])
            }
            fn capture(
                &self,
                _: &QuotaProbePlan,
                _: Option<&AccountRecord>,
            ) -> Result<ProbeCapture, ProbeFailure> {
                if let Some(failure) = self.failure {
                    return Err(failure);
                }
                Ok(ProbeCapture {
                    stdout: if self.malformed {
                        b"{".to_vec()
                    } else {
                        include_bytes!("../../providers/src/quota/fixtures/codex-app-server.json")
                            .to_vec()
                    },
                    stderr: vec![],
                    exit_code: Some(0),
                    overflowed: false,
                })
            }
            fn login_expiry_unix_seconds(&self) -> Option<i64> {
                self.expiry
            }
        }
        for (failure, malformed, expected_reason, expected_state) in [
            (None, false, None, ReadinessState::Ready),
            (
                Some(ProbeFailure::RefreshDeferred),
                false,
                Some(ReadinessReason::NotProbed),
                ReadinessState::Unknown,
            ),
            (
                None,
                true,
                Some(ReadinessReason::CommandFailure),
                ReadinessState::Unavailable,
            ),
            (
                Some(ProbeFailure::MissingCli),
                false,
                Some(ReadinessReason::MissingExecutable),
                ReadinessState::Unavailable,
            ),
            (
                Some(ProbeFailure::Auth),
                false,
                Some(ReadinessReason::SignedOut),
                ReadinessState::Unavailable,
            ),
            (
                Some(ProbeFailure::LoginExpired),
                false,
                Some(ReadinessReason::LoginExpired),
                ReadinessState::Unavailable,
            ),
            (
                Some(ProbeFailure::AccountMismatch),
                false,
                Some(ReadinessReason::AccountMismatch),
                ReadinessState::Unavailable,
            ),
            (
                Some(ProbeFailure::Network),
                false,
                Some(ReadinessReason::CommandFailure),
                ReadinessState::Unavailable,
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let mut inputs = provenant_core::RootInputs::new(
                temp.path().join("home"),
                temp.path().join("checkout"),
            );
            inputs.state_dir = Some(temp.path().join("state"));
            let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
            let command = Quota::Tick {
                adapter: Filter {
                    adapter: Some("codex".into()),
                },
                trigger: Trigger::Manual,
                power: Power::Ac,
            };
            let expiry = SystemClock::new().unix_seconds() + 60;
            let expiry = (failure.is_none() && !malformed).then_some(expiry);
            let (report, _) = execute(
                &command,
                &roots,
                provenant_providers::REGISTRY,
                &Effects {
                    failure,
                    malformed,
                    expiry,
                },
            )?;
            assert_eq!(
                report.accounts[0].error,
                if malformed {
                    Some(ProbeFailure::Malformed)
                } else {
                    failure
                }
            );
            if failure == Some(ProbeFailure::RefreshDeferred) {
                assert_eq!(report.accounts[0].status, QuotaStatus::RefreshPending);
                assert!(report.accounts[0].repair.is_none());
            }
            let login = report.accounts[0].login_expiry.as_ref().unwrap();
            assert_eq!(login.expires_unix_seconds, expiry);
            assert_eq!(
                login.state,
                if expiry.is_some() {
                    LoginExpiryState::Expiring
                } else {
                    LoginExpiryState::Unknown
                }
            );
            let human = quota_human(&report);
            assert!(
                human.contains(if expiry.is_some() {
                    "login expiring"
                } else {
                    "login expiry unknown"
                }),
                "{human}"
            );
            if expiry.is_some() {
                assert!(
                    human.contains("account-specific login remedy unavailable"),
                    "{human}"
                );
            }
            let json = serde_json::to_value(&report)?;
            assert_eq!(
                json["accounts"][0]["login_expiry"]["state"],
                if expiry.is_some() {
                    "expiring"
                } else {
                    "unknown"
                }
            );
            // `quota show` reads the account-wide scope published by a tick.
            let read = read_readiness(
                roots.state.as_path(),
                &ReadinessScope {
                    extra: Default::default(),
                    host: LOCAL_HOST.into(),
                    adapter: "codex".into(),
                    account_key: "key".into(),
                    route: provenant_quota::ReadinessRoute::Account,
                },
                SystemClock::new().unix_seconds(),
                &provenant_quota::DEFAULT_FRESHNESS,
            );
            assert_eq!(read.reason, expected_reason, "{failure:?}/{malformed}");
            assert_eq!(read.state, expected_state, "{failure:?}/{malformed}");
        }
        Ok(())
    }

    #[test]
    fn readiness_edge_rejects_damaged_wrong_mode_and_oversized_files()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let readiness = child(&root, OsStr::new(READINESS_DIRECTORY))?;
        let _account = child(&readiness, OsStr::new("key"))?;
        let path = temp.path().join("readiness/key/claude.json");
        let scope = ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: "claude".into(),
            account_key: "key".into(),
            route: provenant_quota::ReadinessRoute::from_text("claude/model"),
        };
        let file = ReadinessFile {
            extra: Default::default(),
            schema_version: provenant_quota::READINESS_SCHEMA_VERSION,
            login: None,
            records: vec![provenant_quota::RouteReadiness {
                extra: Default::default(),
                schema_version: provenant_quota::READINESS_SCHEMA_VERSION,
                scope: scope.clone(),
                state: ReadinessState::Ready,
                reason: None,
                observed_unix_seconds: 100,
                expires_unix_seconds: 200,
                reset_unix_seconds: None,
                evidence_ref: Some("fixture".into()),
            }],
        };
        let valid = serde_json::to_vec(&file)?;
        for (bytes, mode, expected) in [
            (valid.clone(), 0o600, ReadinessState::Ready),
            (b"{".to_vec(), 0o600, ReadinessState::Unknown),
            (valid, 0o644, ReadinessState::Unknown),
            (
                vec![b' '; MAX_RECORD_BYTES as usize + 1],
                0o600,
                ReadinessState::Unknown,
            ),
        ] {
            std::fs::write(&path, bytes)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
            let read = read_readiness(
                temp.path(),
                &scope,
                150,
                &provenant_quota::DEFAULT_FRESHNESS,
            );
            assert_eq!(read.state, expected);
            if expected == ReadinessState::Unknown {
                assert_eq!(read.reason, Some(ReadinessReason::InvalidEvidence));
            }
        }
        Ok(())
    }

    #[test]
    fn an_older_readiness_shape_is_dropped_while_damage_stays_an_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = private(temp.path())?;
        let readiness = child(&root, OsStr::new(READINESS_DIRECTORY))?;
        let _account = child(&readiness, OsStr::new("key"))?;
        let path = temp.path().join("readiness/key/claude.json");
        let write = |bytes: &[u8]| -> Result<(), Box<dyn std::error::Error>> {
            std::fs::write(&path, bytes)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        };
        // The version-1 shape named the route as a string.
        write(
            br#"{"schema_version":1,"records":[{"schema_version":1,"scope":{"host":"local","adapter":"claude","account_key":"key","route":"claude/model"},"state":"ready","observed_unix_seconds":100,"expires_unix_seconds":200}]}"#,
        )?;
        assert!(recorded_readiness_file(temp.path(), "claude", "key")?.is_none());
        write(b"{")?;
        assert!(recorded_readiness_file(temp.path(), "claude", "key").is_err());
        Ok(())
    }

    #[test]
    fn probe_failure_readiness_is_account_wide_and_a_fresh_success_clears_it()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let state = temp.path();
        let dir = child(&private(state)?, OsStr::new("quota"))?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: "agy".into(),
            account_key: "work".into(),
            label: "work".into(),
        };
        let mut records = Vec::new();
        let mut initial = AccountRecord::empty(account.clone());
        initial.revision = 1;
        let now = SystemClock::new().unix_seconds();
        initial.refusals = (0..provenant_quota::MAX_READINESS_RECORDS)
            .map(|i| provenant_quota::Refusal {
                extra: Default::default(),
                account: account.clone(),
                model: format!("model-{i}"),
                pool: Some(format!("pool-{i}")),
                observed_unix_seconds: now - 10,
                resets_unix_seconds: Some(now + 600),
            })
            .collect();
        write_intent(
            &dir,
            state,
            &UpdateIntent {
                account: account.clone(),
                expected: None,
                replacement: Some(initial),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;

        let current = records[0].clone();
        let mut failed = current.clone();
        failed.revision += 1;
        failed.last_error = Some(ProbeFailure::Network);
        let failure = UpdateIntent {
            account: account.clone(),
            expected: Some(current),
            replacement: Some(failed),
            clear_provider_observations: false,
            readiness_probe_result: Some(Some(ReadinessReason::ProbeTimeout)),
            login_probe_expiry: None,
        };
        write_intent(&dir, state, &failure, &mut records)?;
        let route = ReadinessScope {
            extra: Default::default(),
            host: LOCAL_HOST.into(),
            adapter: "agy".into(),
            account_key: "work".into(),
            route: provenant_quota::ReadinessRoute::from_text("agy/model"),
        };
        let held = read_readiness(
            state,
            &route,
            SystemClock::new().unix_seconds(),
            &provenant_quota::DEFAULT_FRESHNESS,
        );
        assert_eq!(held.state, ReadinessState::Unavailable);
        assert_eq!(held.reason, Some(ReadinessReason::ProbeTimeout));

        let current = records[0].clone();
        let mut succeeded = current.clone();
        succeeded.revision += 1;
        succeeded.last_error = None;
        let success = UpdateIntent {
            account,
            expected: Some(current),
            replacement: Some(succeeded),
            clear_provider_observations: false,
            readiness_probe_result: Some(None),
            login_probe_expiry: None,
        };
        write_intent(&dir, state, &success, &mut records)?;
        assert_eq!(
            read_readiness(
                state,
                &route,
                SystemClock::new().unix_seconds(),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .state,
            ReadinessState::Unknown
        );
        let pool = ReadinessScope {
            route: provenant_quota::ReadinessRoute::pool("pool-0"),
            ..route.clone()
        };
        assert_eq!(
            read_readiness(
                state,
                &pool,
                SystemClock::new().unix_seconds(),
                &provenant_quota::DEFAULT_FRESHNESS
            )
            .reason,
            Some(ReadinessReason::ProviderRefusal)
        );
        let bytes = std::fs::read(state.join("quota/work/agy.json"))?;
        assert_eq!(AccountRecord::decode(&bytes)?, records[0]);
        Ok(())
    }

    #[test]
    fn drop_removes_empty_orphan_quota_directory() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let dir = private(temp.path())?;
        let account = AccountScope {
            extra: Default::default(),
            adapter: "opencode".into(),
            account_key: "go".into(),
            label: "go".into(),
        };
        let mut records = Vec::new();
        let mut initial = AccountRecord::empty(account.clone());
        initial.revision = 1;
        let add = UpdateIntent {
            account: account.clone(),
            expected: None,
            replacement: Some(initial),
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        };
        write_intent(&dir, temp.path(), &add, &mut records)?;
        // The state root is explicit, so a directory not named quota still signals.
        assert_eq!(provenant_os::changes::read(temp.path())?.quota, Some(1));
        assert_eq!(records.len(), 1);
        assert!(dir.open_verified_directory(OsStr::new("go")).is_ok());

        let drop_intent = UpdateIntent {
            account: account.clone(),
            expected: Some(records[0].clone()),
            replacement: None,
            clear_provider_observations: false,
            readiness_probe_result: None,
            login_probe_expiry: None,
        };
        write_intent(&dir, temp.path(), &drop_intent, &mut records)?;
        assert_eq!(records.len(), 0);
        assert!(dir.open_verified_directory(OsStr::new("go")).is_err());

        // Pre-existing empty orphan directory is cleaned up by clean_orphan_dirs.
        let orphan = child(&dir, OsStr::new("anese"))?;
        drop(orphan);
        assert!(dir.open_verified_directory(OsStr::new("anese")).is_ok());
        clean_orphan_dirs(&dir)?;
        assert!(dir.open_verified_directory(OsStr::new("anese")).is_err());
        Ok(())
    }

    #[test]
    fn quota_human_and_json_display_partial_ledger_with_calibration()
    -> Result<(), Box<dyn std::error::Error>> {
        let account = AccountScope {
            extra: Default::default(),
            adapter: "opencode".into(),
            account_key: "go".into(),
            label: "go".into(),
        };
        let mut record = AccountRecord::empty(account.clone());
        record.snapshot = Some(QuotaSnapshot {
            extra: Default::default(),
            schema_version: 1,
            account: account.clone(),
            revision: 0,
            status: QuotaStatus::Available,
            observed_unix_seconds: 100,
            source_ref: "quota.provider.opencode".into(),
            authority_ref: None,
            windows: vec![QuotaWindow {
                extra: Default::default(),
                pool: "five_hour".into(),
                used_basis_points: 401,
                resets_unix_seconds: None,
                window_seconds: Some(18_000),
            }],
            details: Some(QuotaDetails {
                plan: Some("go".into()),
                ..Default::default()
            }),
        });
        let mut records = vec![record];
        let mut settings = Settings::default();
        settings.calibration.insert(
            "go".into(),
            Calibration {
                five_hour: Some(43),
                seven_day: Some(17),
                thirty_day: Some(59),
                expires: provenant_core::WallTime::parse_rfc3339("2026-11-04T00:00:00Z").unwrap(),
            },
        );
        settings.apply_calibration(&mut records, 100);
        let report = schedule::report(
            schedule::ReportInputs {
                pools: &|_, _| Vec::new(),
                policies: &provenant_providers::quota_policies(provenant_providers::REGISTRY),
                records: &records,
                detections: &[Detection {
                    adapter: "opencode".into(),
                    accounts: Some(vec![account]),
                    status: QuotaStatus::Available,
                }],
                policy: &provenant_records::policy::Policy::default(),
                freshness: &provenant_quota::DEFAULT_FRESHNESS,
                readiness: &[],
            },
            &QuotaQuery { adapter: None },
            100,
            "/report.json".into(),
        )?;
        let human = quota_human(&report);
        let snapshot = report.accounts[0].snapshot.as_ref().unwrap();
        assert!(pool_states(snapshot).unwrap().contains("five_hour >=43%"));
        assert!(
            quota_summary(&report)
                .0
                .lines
                .iter()
                .any(|line| line.contains("five_hour >=43%"))
        );
        assert!(
            human.contains("source: local-ledger; coverage: partial (lower bound, this host only)"),
            "{human}"
        );
        assert!(human.contains("43.00% used"), "{human}");
        let json = serde_json::to_value(&report)?;
        assert_eq!(
            json["accounts"][0]["snapshot"]["details"]["coverage"],
            "partial"
        );
        assert_eq!(
            json["accounts"][0]["snapshot"]["windows"][0]["used_basis_points"],
            4300
        );
        Ok(())
    }

    #[test]
    fn quota_human_output_prints_three_of_three_current_readings() {
        let accounts =
            [("claude", "michael"), ("claude", "pro"), ("codex", "work")].map(|(adapter, key)| {
                AccountScope {
                    extra: Default::default(),
                    adapter: adapter.into(),
                    account_key: key.into(),
                    label: key.into(),
                }
            });
        let records: Vec<_> = accounts
            .iter()
            .map(|a| {
                let mut r = AccountRecord::empty(a.clone());
                r.revision = 1;
                r.snapshot = Some(QuotaSnapshot {
                    extra: Default::default(),
                    schema_version: 1,
                    account: a.clone(),
                    revision: 1,
                    status: QuotaStatus::Available,
                    observed_unix_seconds: 100,
                    source_ref: "fixture".into(),
                    authority_ref: None,
                    windows: vec![],
                    details: None,
                });
                r
            })
            .collect();
        // Include an unregistered cached account and an unsupported source adapter.
        let mut all_records = records;
        all_records.push(AccountRecord::empty(AccountScope {
            extra: Default::default(),
            adapter: "opencode".into(),
            account_key: "go".into(),
            label: "go".into(),
        }));
        let detections = vec![
            Detection {
                adapter: "claude".into(),
                accounts: Some(vec![accounts[0].clone(), accounts[1].clone()]),
                status: QuotaStatus::Available,
            },
            Detection {
                adapter: "codex".into(),
                accounts: Some(vec![accounts[2].clone()]),
                status: QuotaStatus::Available,
            },
            Detection {
                adapter: "cursor".into(),
                accounts: None,
                status: QuotaStatus::Unsupported,
            },
            Detection {
                adapter: "opencode".into(),
                accounts: None,
                status: QuotaStatus::Unsupported,
            },
        ];
        let policies = [
            QuotaPolicy {
                adapter: "claude",
                timer_seconds: 300,
                panel_seconds: 120,
                probe_seconds: 14,
                low_power: true,
                solo: false,
            },
            QuotaPolicy {
                adapter: "codex",
                timer_seconds: 300,
                panel_seconds: 120,
                probe_seconds: 14,
                low_power: true,
                solo: false,
            },
        ];
        let rep = schedule::report(
            schedule::ReportInputs {
                pools: &|_, _| Vec::new(),
                policies: &policies,
                records: &all_records,
                detections: &detections,
                policy: &provenant_records::policy::Policy::default(),
                freshness: &provenant_quota::DEFAULT_FRESHNESS,
                readiness: &[],
            },
            &QuotaQuery { adapter: None },
            100,
            "/report.json".into(),
        )
        .unwrap();
        assert_eq!(rep.coverage.known, 3);
        assert_eq!(rep.coverage.total, 3);
        let headline = format!(
            "Quota: {}/{} current readings\n",
            rep.coverage.known, rep.coverage.total
        );
        assert_eq!(headline, "Quota: 3/3 current readings\n");
    }

    struct FixtureAdapter {
        id: &'static str,
        auth_required: bool,
    }
    impl provenant_providers::Adapter for FixtureAdapter {
        fn id(&self) -> &'static str {
            self.id
        }
        fn account(
            &self,
            _: &provenant_providers::StreamState,
        ) -> Result<provenant_providers::AccountDetection, provenant_providers::ProviderError>
        {
            Ok(if self.auth_required {
                provenant_providers::AccountDetection::AuthRequired
            } else {
                provenant_providers::AccountDetection::Unknown
            })
        }
        fn prepare(
            &self,
            _: provenant_providers::PrepareInput<'_>,
        ) -> Result<provenant_providers::LaunchSpec, provenant_providers::ProviderError> {
            unimplemented!()
        }
        fn stream(
            &self,
            continuation: Option<&provenant_providers::Continuation>,
            policy: &provenant_records::policy::Policy,
        ) -> Result<provenant_providers::StreamState, provenant_providers::ProviderError> {
            provenant_providers::claude::REGISTRATION
                .adapter
                .stream(continuation, policy)
        }
        fn observe(
            &self,
            _: &mut provenant_providers::StreamState,
            _: &[u8],
        ) -> Result<Vec<provenant_providers::ProviderEvent>, provenant_providers::ProviderError>
        {
            unimplemented!()
        }
        fn finish(
            &self,
            _: provenant_providers::StreamState,
            _: provenant_providers::ExitObservation,
        ) -> Result<provenant_providers::ProviderOutcome, provenant_providers::ProviderError>
        {
            unimplemented!()
        }
        fn continuation(
            &self,
            _: &provenant_providers::ProviderOutcome,
            _: &provenant_records::ResolvedRoute,
            _: &str,
        ) -> Result<provenant_providers::Continuation, provenant_providers::ProviderError> {
            unimplemented!()
        }
        fn validate_provenance(
            &self,
            _: &provenant_providers::RouteProvenance<'_>,
        ) -> Result<provenant_providers::VerifiedLineage, provenant_providers::ProviderError>
        {
            unimplemented!()
        }
    }

    static AUTH_REQUIRED_ADAPTER: FixtureAdapter = FixtureAdapter {
        id: "claude",
        auth_required: true,
    };

    #[test]
    fn auth_required_adapter_with_registered_account_shows_stale_cached_reading() {
        let policy = QuotaPolicy {
            adapter: "claude",
            timer_seconds: 300,
            panel_seconds: 120,
            probe_seconds: 14,
            low_power: true,
            solo: false,
        };
        let registration = provenant_providers::Registration {
            adapter: &AUTH_REQUIRED_ADAPTER,
            quota_source: provenant_providers::claude::REGISTRATION.quota_source,
            stdout_decoder: None,
            stderr_decoder: None,
            display_name: "Claude",
            quota: policy,
            reconcile_account: None,
            model_offers_sink: None,
        };
        let account = AccountScope {
            extra: Default::default(),
            adapter: "claude".into(),
            account_key: "michael".into(),
            label: "michael".into(),
        };
        let configured = vec![account.clone()];
        let detected = detections(
            &[registration],
            &configured,
            &provenant_records::policy::Policy::default(),
        );
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].status, QuotaStatus::AuthRequired);
        assert_eq!(detected[0].accounts, Some(configured.clone()));
    }

    #[test]
    fn registry_only_quota_source_is_probed_and_reported() -> Result<(), Box<dyn std::error::Error>>
    {
        struct Source;
        impl provenant_providers::QuotaSource for Source {
            fn adapter_id(&self) -> &'static str {
                "fixture-provider"
            }
            fn probe(
                &self,
                account: &AccountScope,
                input: &QuotaProbeInput,
            ) -> Result<QuotaProbePlan, QuotaError> {
                Ok(QuotaProbePlan {
                    kind: QuotaEffectKind::Command,
                    account: account.clone(),
                    input: input.clone(),
                })
            }
            fn capture(
                &self,
                _: &provenant_providers::quota_live::LiveQuota,
                _: &QuotaProbePlan,
                _: Option<&AccountRecord>,
            ) -> Result<ProbeCapture, ProbeFailure> {
                Err(ProbeFailure::Disabled)
            }
            fn decode(
                &self,
                plan: &QuotaProbePlan,
                _: &ProbeCapture,
            ) -> Result<QuotaSnapshot, QuotaError> {
                Ok(QuotaSnapshot {
                    extra: Default::default(),
                    schema_version: 1,
                    account: plan.account.clone(),
                    revision: 0,
                    status: QuotaStatus::Available,
                    observed_unix_seconds: plan.input.now_unix_seconds,
                    source_ref: "fixture".into(),
                    authority_ref: None,
                    windows: vec![],
                    details: None,
                })
            }
        }
        struct Effects(std::cell::Cell<u32>);
        impl QuotaEffects for Effects {
            fn accounts(&self) -> Result<Vec<AccountScope>, QuotaError> {
                Ok(vec![AccountScope {
                    extra: Default::default(),
                    adapter: "fixture-provider".into(),
                    account_key: "work".into(),
                    label: "work".into(),
                }])
            }
            fn capture(
                &self,
                _: &QuotaProbePlan,
                _: Option<&AccountRecord>,
            ) -> Result<ProbeCapture, ProbeFailure> {
                self.0.set(self.0.get() + 1);
                Ok(ProbeCapture {
                    stdout: vec![],
                    stderr: vec![],
                    exit_code: Some(0),
                    overflowed: false,
                })
            }
        }
        static ADAPTER: FixtureAdapter = FixtureAdapter {
            id: "fixture-provider",
            auth_required: false,
        };
        static SOURCE: Source = Source;
        let registry = [provenant_providers::Registration {
            adapter: &ADAPTER,
            quota_source: Some(&SOURCE),
            stdout_decoder: None,
            stderr_decoder: None,
            display_name: "Fixture",
            quota: QuotaPolicy {
                adapter: "fixture-provider",
                timer_seconds: 300,
                panel_seconds: 120,
                probe_seconds: 10,
                low_power: true,
                solo: false,
            },
            reconcile_account: None,
            model_offers_sink: None,
        }];
        let temp = tempfile::tempdir()?;
        let mut inputs =
            provenant_core::RootInputs::new(temp.path().join("home"), temp.path().join("checkout"));
        inputs.state_dir = Some(temp.path().join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let effects = Effects(std::cell::Cell::new(0));
        let (report, probed) = execute(
            &Quota::Tick {
                adapter: Filter {
                    adapter: Some("fixture-provider".into()),
                },
                trigger: Trigger::Manual,
                power: Power::Ac,
            },
            &roots,
            &registry,
            &effects,
        )?;
        assert!(probed);
        assert_eq!(effects.0.get(), 1);
        let row = report
            .accounts
            .iter()
            .find(|row| row.account.adapter == "fixture-provider")
            .ok_or("fixture quota row")?;
        assert_eq!(row.status, QuotaStatus::Available);
        assert!(row.snapshot.is_some());

        // A fresh quota snapshot does not replace missing readiness evidence.
        // Once the configured panel interval has elapsed, a timer tick refreshes it.
        let root = private(roots.state.as_path())?;
        let dir = child(&root, OsStr::new("quota"))?;
        let mut records = read_cache(&roots)?;
        let previous = records.first().ok_or("fixture quota record")?.clone();
        let mut replacement = previous.clone();
        replacement.revision += 1;
        replacement.last_attempt_unix_seconds = Some(SystemClock::new().unix_seconds() - 180);
        write_intent(
            &dir,
            roots.state.as_path(),
            &UpdateIntent {
                account: previous.account.clone(),
                expected: Some(previous),
                replacement: Some(replacement),
                clear_provider_observations: false,
                readiness_probe_result: None,
                login_probe_expiry: None,
            },
            &mut records,
        )?;
        std::fs::remove_file(
            roots
                .state
                .as_path()
                .join("readiness/work/fixture-provider.json"),
        )?;
        let (report, probed) = execute(
            &Quota::Tick {
                adapter: Filter {
                    adapter: Some("fixture-provider".into()),
                },
                trigger: Trigger::Timer,
                power: Power::Ac,
            },
            &roots,
            &registry,
            &effects,
        )?;
        assert!(probed);
        assert_eq!(effects.0.get(), 2);
        assert_eq!(report.accounts[0].status, QuotaStatus::Available);
        assert!(
            recorded_readiness_file(roots.state.as_path(), "fixture-provider", "work")?.is_some()
        );
        let (_, probed) = execute(
            &Quota::Tick {
                adapter: Filter {
                    adapter: Some("fixture-provider".into()),
                },
                trigger: Trigger::Timer,
                power: Power::Ac,
            },
            &roots,
            &registry,
            &effects,
        )?;
        assert_eq!(effects.0.get(), 2);
        assert!(!probed);
        Ok(())
    }

    // Writers that hold only the state directory publish derived readiness
    // under the configured freshness, not the compiled default.
    #[test]
    fn state_writers_read_the_configured_freshness() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        assert_eq!(
            state_freshness(temp.path()),
            provenant_quota::FreshnessPolicy::default()
        );
        std::fs::write(
            temp.path().join("config.toml"),
            "schema_version=1\n[domains.quota.freshness]\nreadiness_min_seconds=500\nrefusal_seconds=60\n",
        )?;
        let freshness = state_freshness(temp.path());
        assert_eq!(freshness.readiness_min_seconds, 500);
        assert_eq!(freshness.refusal_seconds, 60);
        assert_eq!(freshness.readiness_expiry(100, 60), 600);
        Ok(())
    }
}
