//! Settings for the `wait` verb. Source cadence remains overridable.
use provenant_config::{ConfigError, DomainConfig, DomainSection, FieldMetadata, SectionError};
use provenant_core::DurationMicros;
use provenant_fabric_runtime::coordination::{LOCAL_OBSERVATION_INTERVAL_KEY, ObservationSettings};
use provenant_records::warning::{Warning, warn};
use serde::{Deserialize, Serialize};

/// The configuration path every wait setting key starts with.
pub const SECTION_KEY: &str = "domains.wait";
/// The key that bounds every wait budget.
pub const MAX_TIMEOUT_KEY: &str = "domains.wait.max_timeout_seconds";
/// The default budget for `--pr --until complete` or `merged`, long enough for a normal CI run.
pub const COMPLETE_TIMEOUT_KEY: &str = "domains.wait.pr_complete_timeout_seconds";
/// The key whose effective source a pinned wait publishes on its subject.
pub const PR_HEAD_POLICY_KEY: &str = "domains.wait.pr_head_policy";
/// The key that selects where a pull request wait takes its head from.
pub const PR_HEAD_SOURCE_KEY: &str = "domains.wait.pr_head_source";
/// The key that selects what a wait does when its forge head is unavailable.
pub const PR_HEAD_UNPINNED_KEY: &str = "domains.wait.pr_head_unpinned";

/// The choices `domains.wait.pr_head_policy` accepts.
pub const PR_HEAD_POLICY_CHOICES: &[&str] = &["pinned", "follow_latest"];
/// The choices `domains.wait.pr_head_source` accepts.
pub const PR_HEAD_SOURCE_CHOICES: &[&str] = &["auto", "forge", "local"];
/// The choices `domains.wait.pr_head_unpinned` accepts.
pub const PR_HEAD_UNPINNED_CHOICES: &[&str] = &["first_sample", "refuse"];

/// Where a `wait --pr` takes the head it pins at admission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrHeadSource {
    /// The local tip when it differs from the forge head, else the forge head.
    #[default]
    Auto,
    /// Always the head the forge reports, ignoring a differing local tip.
    Forge,
    /// The local tip of the PR branch; fall back to the forge with a warning.
    Local,
}
impl PrHeadSource {
    /// The configured spelling of this choice.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Forge => "forge",
            Self::Local => "local",
        }
    }
}

/// What a `wait --pr` does when the forge head cannot be read at admission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrHeadUnpinned {
    /// Warn and let the first successful observation pin the subject.
    #[default]
    FirstSample,
    /// Settle unsuccessful with the `head_unpinned` cause at admission.
    Refuse,
}
impl PrHeadUnpinned {
    /// The configured spelling of this choice.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FirstSample => "first_sample",
            Self::Refuse => "refuse",
        }
    }
}

/// The per-project overrides for PR head settings. A project that has no row
/// here keeps the host section's value; the effective key names the row that
/// supplied each value so every report can cite its source.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectWaitConfig {
    /// Overrides `domains.wait.pr_head_policy` for this project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_head_policy: Option<provenant_records::subject::SubjectPolicy>,
    /// Overrides `domains.wait.pr_head_source` for this project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_head_source: Option<PrHeadSource>,
    /// Overrides `domains.wait.pr_head_unpinned` for this project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_head_unpinned: Option<PrHeadUnpinned>,
}

/// The effective PR head settings for one wait, with the key that supplied
/// each value. The invariant: a project row wins over the host section, and
/// the reported key names whichever layer actually supplied the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectivePrHead {
    /// The policy applied when the pinned head moves.
    pub policy: provenant_records::subject::SubjectPolicy,
    /// Where the pinned head is taken from.
    pub source: PrHeadSource,
    /// What happens when no head can be pinned at admission.
    pub unpinned: PrHeadUnpinned,
    /// The key that supplied `policy`.
    pub policy_key: String,
    /// The key that supplied `source`.
    pub source_key: String,
    /// The key that supplied `unpinned`.
    pub unpinned_key: String,
}

/// Whether a project row set a named field, so the reported key names the
/// layer that actually supplied the effective value.
fn row_has(row: &ProjectWaitConfig, field: &str) -> bool {
    match field {
        "pr_head_policy" => row.pr_head_policy.is_some(),
        "pr_head_source" => row.pr_head_source.is_some(),
        "pr_head_unpinned" => row.pr_head_unpinned.is_some(),
        _ => false,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Default budget for a `--pr --until complete` or `merged` wait, which must outlast CI.
    pub pr_complete_timeout_seconds: u64,
    pub timeout_seconds: u64,
    pub max_timeout_seconds: Option<u64>,
    pub local_interval_ms: u64,
    pub pr_interval_ms: u64,
    pub pr_slow_interval_ms: u64,
    pub pr_near_end_window_ms: u64,
    pub pr_conditional_requests: bool,
    /// Host forge event source: auto, webhook, or poll.
    pub forge_source: String,
    pub max_targets: u64,
    pub pr_read_timeout_seconds: u64,
    /// How long a pull request wait holds a settling reading pending while
    /// Actions has reported no run for its head. Zero settles at once.
    pub actions_grace_seconds: u64,
    /// Policy for a pull request head that moves during a wait.
    pub pr_head_policy: provenant_records::subject::SubjectPolicy,
    /// Where a pull request wait takes the head it pins at admission.
    pub pr_head_source: PrHeadSource,
    /// What a pull request wait does when its forge head is unavailable.
    pub pr_head_unpinned: PrHeadUnpinned,
    /// Per-project overrides of the PR head settings.
    #[serde(default)]
    pub projects: std::collections::BTreeMap<String, ProjectWaitConfig>,
    /// How long a wait's store preflight tolerates a momentarily busy store
    /// before it refuses. The final snapshot stays deliberately nonblocking.
    pub preflight_busy_timeout_ms: u64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            pr_complete_timeout_seconds: 3600,
            timeout_seconds: 300,
            max_timeout_seconds: None,
            local_interval_ms: 500,
            pr_interval_ms: 5000,
            pr_slow_interval_ms: 15000,
            pr_near_end_window_ms: 30000,
            pr_conditional_requests: true,
            forge_source: "auto".into(),
            max_targets: 64,
            pr_read_timeout_seconds: 60,
            actions_grace_seconds: 60,
            pr_head_policy: provenant_records::subject::SubjectPolicy::Pinned,
            pr_head_source: PrHeadSource::Auto,
            pr_head_unpinned: PrHeadUnpinned::FirstSample,
            projects: Default::default(),
            preflight_busy_timeout_ms: 2000,
        }
    }
}
/// Where each effective wait setting came from. When the configuration file
/// could not be read, every setting is its compiled default and `unavailable`
/// says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    profile: provenant_config::Profile,
    origins: std::collections::BTreeMap<String, provenant_config::Origin>,
    unavailable: Option<String>,
}
impl Origin {
    /// Every setting from the compiled profile.
    pub fn compiled(profile: provenant_config::Profile) -> Self {
        Self {
            profile,
            origins: Default::default(),
            unavailable: None,
        }
    }

    /// The layer that set `key`; a key no layer names is compiled.
    pub fn of(&self, key: &str) -> provenant_config::Origin {
        self.origins
            .get(key)
            .cloned()
            .unwrap_or(provenant_config::Origin::Compiled {
                profile: self.profile,
            })
    }

    /// Why compiled defaults apply, when the configuration was unreadable.
    pub fn unavailable(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    /// The typed source of `key`: the compiled profile, the host config file,
    /// or a host-project config file, each with `FILE#KEY` as its origin.
    pub fn source(&self, key: &str) -> provenant_records::Source {
        use provenant_records::{Layer, Source};
        match self.of(key) {
            provenant_config::Origin::Compiled { profile } => {
                Source::at(Layer::Default, format!("{}#{key}", profile.as_str()))
            }
            provenant_config::Origin::User { path } => {
                let path = path.as_path_text().unwrap_or("config.toml").to_owned();
                let layer = if path == "config.toml" {
                    Layer::Host
                } else {
                    Layer::HostProject
                };
                Source::at(layer, format!("{path}#{key}"))
            }
        }
    }

    /// `KEY from SOURCE`, the form every wait report names a setting in.
    pub fn describe(&self, key: &str) -> String {
        let source = match self.of(key) {
            provenant_config::Origin::Compiled { profile } => {
                format!("the compiled {} profile", profile.as_str())
            }
            provenant_config::Origin::User { path } => {
                path.as_path_text().unwrap_or("config.toml").to_owned()
            }
        };
        match &self.unavailable {
            Some(reason) => format!("{key} from {source}; configuration unavailable: {reason}"),
            None => format!("{key} from {source}"),
        }
    }

    /// The local paced-reread cadence these settings select.
    pub fn local_cadence(&self, settings: &Settings) -> LocalCadence {
        LocalCadence {
            interval: std::time::Duration::from_millis(settings.local_interval_ms),
            source: self.describe(LOCAL_OBSERVATION_INTERVAL_KEY),
        }
    }

    /// The coordination service's view of the same cadence.
    pub fn observation(&self, settings: &Settings) -> ObservationSettings {
        ObservationSettings {
            local_interval: DurationMicros::from_micros(
                settings.local_interval_ms.saturating_mul(1_000),
            ),
            source: self.of(LOCAL_OBSERVATION_INTERVAL_KEY),
        }
    }
}

/// The paced-reread cadence for local observation and the setting that chose
/// it. Every report of a paced reread renders it through [`Self::every`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCadence {
    pub interval: std::time::Duration,
    source: String,
}
impl LocalCadence {
    /// A cadence from the compiled default profile, for callers without a
    /// resolved configuration.
    pub fn compiled(interval: std::time::Duration) -> Self {
        Origin::compiled(provenant_config::Profile::default()).local_cadence(&Settings {
            local_interval_ms: u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
            ..Settings::default()
        })
    }

    /// `every N ms (KEY from SOURCE)`.
    pub fn every(&self) -> String {
        format!("every {} ms ({})", self.interval.as_millis(), self.source)
    }
}

pub(crate) fn non_wait_observation_settings() -> ObservationSettings {
    Origin::compiled(provenant_config::Profile::default()).observation(&Settings::default())
}

pub(crate) fn observation_settings(
    resolved: &provenant_config::ResolvedConfig<crate::domains::Domains>,
) -> ObservationSettings {
    let (settings, origin) = Settings::resolved(resolved);
    origin.observation(&settings)
}

/// The declared failure policy for reading wait settings. Any configuration the
/// waiter cannot use — unreadable, misplaced or malformed — leaves the wait on
/// its compiled defaults, with a warning naming the source and the reason in
/// every reported source. A single out-of-range value is not a read failure:
/// the loader recovers it with a warning and its origin is compiled.
fn read_failure(error: ConfigError) -> String {
    error.to_string()
}

impl Settings {
    /// The one resolution of `[domains.wait]` for every waiter.
    pub fn resolve(roots: &provenant_core::Roots) -> Result<(Self, Origin), ConfigError> {
        match crate::config_reads::read_for(roots, "wait") {
            Ok(resolved) => Ok(Self::resolved(&resolved)),
            Err(error) => {
                let reason = read_failure(error);
                warn(Warning::new(
                    provenant_records::warning::CONFIG_UNAVAILABLE,
                    format!(
                        "wait settings use compiled defaults; configuration unavailable: {reason}"
                    ),
                    provenant_records::warning::detected_source(
                        provenant_records::warning::CONFIG_UNAVAILABLE,
                    ),
                ));
                let profile = provenant_config::Profile::default();
                Ok((
                    Self::default(),
                    Origin {
                        unavailable: Some(reason),
                        ..Origin::compiled(profile)
                    },
                ))
            }
        }
    }

    /// Wait settings from a configuration a caller has already resolved.
    pub fn resolved(
        resolved: &provenant_config::ResolvedConfig<crate::domains::Domains>,
    ) -> (Self, Origin) {
        let prefix = format!("{}.", SECTION_KEY);
        (
            resolved.domains.wait.clone(),
            Origin {
                profile: resolved.profile,
                origins: resolved
                    .origins
                    .iter()
                    .filter(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, origin)| (key.clone(), origin.clone()))
                    .collect(),
                unavailable: None,
            },
        )
    }

    /// The effective PR head settings for one project, with the key that
    /// supplied each value. A project row wins only for the fields it sets;
    /// the reported key is the one whose origin a report must cite.
    pub fn effective_pr_head(&self, project: Option<&str>) -> EffectivePrHead {
        let override_row = project.and_then(|id| self.projects.get(id));
        let key = |field: &str| match override_row {
            Some(row) if row_has(row, field) => {
                format!(
                    "{SECTION_KEY}.projects.{}.{field}",
                    project.unwrap_or_default()
                )
            }
            _ => format!("{SECTION_KEY}.{field}"),
        };
        EffectivePrHead {
            policy: override_row
                .and_then(|row| row.pr_head_policy)
                .unwrap_or(self.pr_head_policy),
            source: override_row
                .and_then(|row| row.pr_head_source)
                .unwrap_or(self.pr_head_source),
            unpinned: override_row
                .and_then(|row| row.pr_head_unpinned)
                .unwrap_or(self.pr_head_unpinned),
            policy_key: key("pr_head_policy"),
            source_key: key("pr_head_source"),
            unpinned_key: key("pr_head_unpinned"),
        }
    }

    /// The effective wait budget in seconds: the request, else the configured
    /// default, bounded by the configured maximum with a warning naming it.
    pub fn timeout(&self, override_seconds: Option<u64>, origin: &Origin) -> u64 {
        let requested = override_seconds
            .filter(|seconds| *seconds != 0)
            .unwrap_or(self.timeout_seconds);
        self.bounded(requested, origin)
    }

    /// The budget for `--pr --until complete` or `merged`: the request, else the longer
    /// configured completion default, under the same maximum as every wait.
    pub fn complete_timeout(&self, override_seconds: Option<u64>, origin: &Origin) -> u64 {
        let requested = override_seconds
            .filter(|seconds| *seconds != 0)
            .unwrap_or(self.pr_complete_timeout_seconds);
        self.bounded(requested, origin)
    }

    fn bounded(&self, requested: u64, origin: &Origin) -> u64 {
        let maximum = self
            .max_timeout_seconds
            .unwrap_or(provenant_core::MAX_LANE_RUNTIME_SECONDS);
        if requested > maximum {
            warn(
                Warning::new(
                    provenant_records::warning::WAIT_BUDGET_CLAMPED,
                    format!("wait budget clamped to {maximum}s"),
                    provenant_records::warning::detected_source(
                        provenant_records::warning::WAIT_BUDGET_CLAMPED,
                    ),
                )
                .subject(origin.describe(MAX_TIMEOUT_KEY)),
            );
        }
        requested.min(maximum)
    }
}
impl DomainConfig for Settings {
    fn validate(&self) -> Vec<SectionError> {
        let mut errors: Vec<_> = [
            (
                "pr_complete_timeout_seconds",
                self.pr_complete_timeout_seconds,
                1,
                u32::MAX as u64,
            ),
            ("timeout_seconds", self.timeout_seconds, 1, u32::MAX as u64),
            (
                "max_timeout_seconds",
                self.max_timeout_seconds
                    .unwrap_or(provenant_core::MAX_LANE_RUNTIME_SECONDS),
                1,
                u32::MAX as u64,
            ),
            ("local_interval_ms", self.local_interval_ms, 10, 60000),
            ("pr_interval_ms", self.pr_interval_ms, 10, 60000),
            ("pr_slow_interval_ms", self.pr_slow_interval_ms, 10, 60000),
            (
                "pr_near_end_window_ms",
                self.pr_near_end_window_ms,
                0,
                60000,
            ),
            ("max_targets", self.max_targets, 1, 1024),
            (
                "pr_read_timeout_seconds",
                self.pr_read_timeout_seconds,
                1,
                600,
            ),
            ("actions_grace_seconds", self.actions_grace_seconds, 0, 600),
            (
                "preflight_busy_timeout_ms",
                self.preflight_busy_timeout_ms,
                0,
                60000,
            ),
        ]
        .into_iter()
        .filter(|(_, value, min, max)| !(min..=max).contains(&value))
        .map(|(field, ..)| SectionError {
            detail: None,
            field: field.into(),
            code: "range",
        })
        .collect();
        if !matches!(self.forge_source.as_str(), "auto" | "webhook" | "poll") {
            errors.push(SectionError {
                detail: None,
                field: "forge_source".into(),
                code: "choice",
            });
        }
        errors
    }
}
pub const SECTION: DomainSection = DomainSection::new::<Settings>(
    "wait",
    |_| {
        "pr_complete_timeout_seconds = 3600\ntimeout_seconds = 300\nmax_timeout_seconds = 14400\nlocal_interval_ms = 500\npr_interval_ms = 5000\npr_slow_interval_ms = 15000\npr_near_end_window_ms = 30000\npr_conditional_requests = true\nforge_source = \"auto\"\nmax_targets = 64\npr_read_timeout_seconds = 60\nactions_grace_seconds = 60\npr_head_policy = \"pinned\"\npr_head_source = \"auto\"\npr_head_unpinned = \"first_sample\"\npreflight_busy_timeout_ms = 2000\n"
    },
)
.with_fields(&[
    FieldMetadata::int("pr_complete_timeout_seconds", 1, u32::MAX as i64),
    FieldMetadata::int("timeout_seconds", 1, u32::MAX as i64),
    FieldMetadata::int("max_timeout_seconds", 1, u32::MAX as i64),
    FieldMetadata::int("local_interval_ms", 10, 60000),
    FieldMetadata::int("pr_interval_ms", 10, 60000),
    FieldMetadata::int("pr_slow_interval_ms", 10, 60000),
    FieldMetadata::int("pr_near_end_window_ms", 0, 60000),
    FieldMetadata::new("pr_conditional_requests", "bool"),
    FieldMetadata::new("forge_source", "string"),
    FieldMetadata::int("max_targets", 1, 1024),
    FieldMetadata::int("pr_read_timeout_seconds", 1, 600),
    FieldMetadata::int("actions_grace_seconds", 0, 600),
    FieldMetadata::enumeration("pr_head_policy", PR_HEAD_POLICY_CHOICES),
    FieldMetadata::enumeration("pr_head_source", PR_HEAD_SOURCE_CHOICES),
    FieldMetadata::enumeration("pr_head_unpinned", PR_HEAD_UNPINNED_CHOICES),
    FieldMetadata::enumeration("projects.{project}.pr_head_policy", PR_HEAD_POLICY_CHOICES),
    FieldMetadata::enumeration("projects.{project}.pr_head_source", PR_HEAD_SOURCE_CHOICES),
    FieldMetadata::enumeration("projects.{project}.pr_head_unpinned", PR_HEAD_UNPINNED_CHOICES),
    FieldMetadata::int("preflight_busy_timeout_ms", 0, 60000),
]);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_settings_resolve_through_one_failure_policy() {
        #[derive(Debug, PartialEq)]
        enum Expect {
            Configured,
            Default { unavailable: bool },
        }
        let configured = "schema_version=1\n[domains.wait]\nlocal_interval_ms=750\n";
        for (shape, expect) in [
            ("absent", Expect::Default { unavailable: false }),
            ("configured", Expect::Configured),
            ("out of range", Expect::Default { unavailable: false }),
            ("malformed", Expect::Default { unavailable: true }),
            ("unreadable", Expect::Default { unavailable: true }),
        ] {
            let temporary = tempfile::tempdir().expect("temporary directory");
            let mut input = provenant_core::RootInputs::new(
                temporary.path().join("home"),
                temporary.path().join("assets"),
            );
            input.state_dir = Some(temporary.path().join("state"));
            let roots = input
                .resolve(&provenant_os::fs::SystemPathResolver)
                .expect("roots");
            let state = roots.state.as_path();
            std::fs::create_dir_all(state).expect("state directory");
            let config = state.join("config.toml");
            match shape {
                "configured" => std::fs::write(&config, configured).expect("config"),
                "out of range" => std::fs::write(
                    &config,
                    "schema_version=1\n[domains.wait]\nlocal_interval_ms=0\n",
                )
                .expect("config"),
                "malformed" => {
                    std::fs::write(&config, "schema_version=1\n[domains.wait\n").expect("config")
                }
                "unreadable" => {
                    // A link is never followed, so the read fails rather than
                    // finding the file absent.
                    let target = temporary.path().join("elsewhere.toml");
                    std::fs::write(&target, configured).expect("link target");
                    std::os::unix::fs::symlink(&target, &config).expect("link");
                }
                _ => {}
            }
            let observed = match Settings::resolve(&roots) {
                Err(error) => panic!("wait settings warn and default; never refuse: {error}"),
                Ok((settings, origin)) => {
                    let user = matches!(
                        origin.of(LOCAL_OBSERVATION_INTERVAL_KEY),
                        provenant_config::Origin::User { .. }
                    );
                    if user {
                        assert_eq!(settings.local_interval_ms, 750, "{shape}");
                        Expect::Configured
                    } else {
                        assert_eq!(
                            settings.local_interval_ms,
                            Settings::default().local_interval_ms,
                            "{shape}"
                        );
                        let cadence = origin.local_cadence(&settings);
                        assert!(cadence.every().contains(LOCAL_OBSERVATION_INTERVAL_KEY));
                        Expect::Default {
                            unavailable: origin.unavailable().is_some(),
                        }
                    }
                }
            };
            assert_eq!(observed, expect, "{shape}");
        }
    }

    #[test]
    fn pr_head_policy_defaults_and_accepts_only_declared_choices() {
        use provenant_records::subject::SubjectPolicy;
        assert_eq!(Settings::default().pr_head_policy, SubjectPolicy::Pinned);
        for (value, expected) in [
            ("pinned", SubjectPolicy::Pinned),
            ("follow_latest", SubjectPolicy::FollowLatest),
        ] {
            let settings: Settings =
                serde_json::from_value(serde_json::json!({"pr_head_policy": value})).unwrap();
            assert_eq!(settings.pr_head_policy, expected);
        }
        assert!(
            serde_json::from_value::<Settings>(serde_json::json!({"pr_head_policy": "other"}))
                .is_err()
        );
    }

    #[test]
    fn requested_wait_is_bounded_by_the_effective_maximum() {
        for configured in [None, Some(1), Some(90), Some(86400)] {
            let settings = Settings {
                max_timeout_seconds: configured,
                ..Settings::default()
            };
            let maximum = configured.unwrap_or(provenant_core::MAX_LANE_RUNTIME_SECONDS);
            for requested in [
                None,
                Some(0),
                Some(1),
                Some(60),
                Some(21600),
                Some(u64::MAX),
            ] {
                let effective = requested
                    .filter(|n| *n != 0)
                    .unwrap_or(settings.timeout_seconds);
                assert_eq!(
                    settings.timeout(requested, &Origin::compiled(Default::default())),
                    effective.min(maximum)
                );
            }
        }
    }

    #[test]
    fn pr_head_source_and_unpinned_default_and_accept_only_declared_choices() {
        assert_eq!(Settings::default().pr_head_source, PrHeadSource::Auto);
        assert_eq!(
            Settings::default().pr_head_unpinned,
            PrHeadUnpinned::FirstSample
        );
        for value in ["auto", "forge", "local"] {
            let settings: Settings =
                serde_json::from_value(serde_json::json!({"pr_head_source": value})).unwrap();
            assert_eq!(settings.pr_head_source.as_str(), value);
        }
        for value in ["first_sample", "refuse"] {
            let settings: Settings =
                serde_json::from_value(serde_json::json!({"pr_head_unpinned": value})).unwrap();
            assert_eq!(settings.pr_head_unpinned.as_str(), value);
        }
        assert!(
            serde_json::from_value::<Settings>(serde_json::json!({"pr_head_source": "other"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<Settings>(serde_json::json!({"pr_head_unpinned": "other"}))
                .is_err()
        );
    }

    #[test]
    fn pr_head_project_overrides_win_and_name_the_supplying_key() {
        use provenant_records::subject::SubjectPolicy;
        let mut settings = Settings::default();
        settings.projects.insert(
            "demo".into(),
            ProjectWaitConfig {
                pr_head_policy: Some(SubjectPolicy::FollowLatest),
                pr_head_source: Some(PrHeadSource::Forge),
                ..ProjectWaitConfig::default()
            },
        );
        let effective = settings.effective_pr_head(Some("demo"));
        assert_eq!(effective.policy, SubjectPolicy::FollowLatest);
        assert_eq!(effective.source, PrHeadSource::Forge);
        assert_eq!(effective.unpinned, PrHeadUnpinned::FirstSample);
        assert_eq!(
            effective.policy_key,
            "domains.wait.projects.demo.pr_head_policy"
        );
        assert_eq!(
            effective.source_key,
            "domains.wait.projects.demo.pr_head_source"
        );
        // An unset field keeps the host key, so its origin stays truthful.
        assert_eq!(effective.unpinned_key, PR_HEAD_UNPINNED_KEY);
        let host = settings.effective_pr_head(Some("other"));
        assert_eq!(host.policy, SubjectPolicy::Pinned);
        assert_eq!(host.policy_key, PR_HEAD_POLICY_KEY);
        assert_eq!(host.source_key, PR_HEAD_SOURCE_KEY);
    }

    #[test]
    fn complete_wait_defaults_to_an_hour_and_respects_overrides() {
        let origin = Origin::compiled(Default::default());
        let settings = Settings::default();
        assert_eq!(settings.pr_complete_timeout_seconds, 3600);
        assert_eq!(settings.complete_timeout(None, &origin), 3600);
        assert_eq!(settings.complete_timeout(Some(0), &origin), 3600);
        assert_eq!(settings.complete_timeout(Some(120), &origin), 120);
        // A configured default replaces the hour, but an explicit --timeout wins.
        let configured = Settings {
            pr_complete_timeout_seconds: 7200,
            ..Settings::default()
        };
        assert_eq!(configured.complete_timeout(None, &origin), 7200);
        assert_eq!(configured.complete_timeout(Some(120), &origin), 120);
        // The shared maximum still bounds a completion wait.
        let bounded = Settings {
            max_timeout_seconds: Some(600),
            ..Settings::default()
        };
        assert_eq!(bounded.complete_timeout(None, &origin), 600);
        assert_eq!(bounded.complete_timeout(Some(7200), &origin), 600);
    }
}
