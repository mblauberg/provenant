//! The lanes domain: what the host declares for each project's lane access.
//! Its settings live here, below the binary, so the Git transport guard can
//! read the same declared writable paths and cache roots that provider launch grants.
use crate::{DomainConfig, DomainSection, FieldMetadata, SectionError};
use provenant_records::UserSkillsMode;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LanesSettings {
    pub user_skills: UserSkillsMode,
    pub skill_stage_max_bytes: u64,
    #[serde(default)]
    pub projects: std::collections::BTreeMap<String, ProjectLanesConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectLanesConfig {
    #[serde(default)]
    pub user_skills: Option<UserSkillsMode>,
    #[serde(default)]
    pub shared_paths: Vec<PathBuf>,
    /// Existing paths this project's writers may read but not write.
    #[serde(default)]
    pub read_paths: Vec<PathBuf>,
    /// Capability grants for this project's writer lanes.
    #[serde(default)]
    pub grants: Vec<String>,
    #[serde(default)]
    pub exec_roots: Vec<PathBuf>,
    /// Project-declared environment values for build and package caches.
    #[serde(default)]
    pub cache_env: std::collections::BTreeMap<String, String>,
}

impl Default for LanesSettings {
    fn default() -> Self {
        Self {
            user_skills: UserSkillsMode::default(),
            skill_stage_max_bytes: 16 * 1024 * 1024,
            projects: Default::default(),
        }
    }
}

impl LanesSettings {
    pub fn user_skills_for(&self, project: Option<&str>) -> UserSkillsMode {
        project
            .and_then(|id| self.projects.get(id))
            .and_then(|p| p.user_skills)
            .unwrap_or(self.user_skills)
    }
}

impl DomainConfig for LanesSettings {
    fn validate(&self) -> Vec<SectionError> {
        let mut errors = Vec::new();
        for (project, settings) in &self.projects {
            for name in settings.cache_env.keys() {
                if !valid_environment_name(name) {
                    errors.push(SectionError {
                        field: format!("projects.{project}.cache_env.{name}"),
                        code: "invalid_cache_environment_name",
                        detail: Some("environment names must use ASCII letters, digits and underscores and cannot start with a digit"),
                    });
                } else if reserved_cache_environment_name(name) {
                    errors.push(SectionError {
                        field: format!("projects.{project}.cache_env.{name}"),
                        code: "reserved_cache_environment_name",
                        detail: Some("cache settings cannot replace host identity, provider credentials, Git configuration or Provenant variables"),
                    });
                }
            }
            for (name, value) in &settings.cache_env {
                if !Path::new(value).is_absolute() {
                    errors.push(SectionError {
                        field: format!("projects.{project}.cache_env.{name}"),
                        code: "cache_environment_path_not_absolute",
                        detail: Some("cache environment values must be absolute directory paths"),
                    });
                }
            }
        }
        errors
    }
}

fn valid_environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn reserved_cache_environment_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    matches!(
        name.as_str(),
        "PATH"
            | "HOME"
            | "SHELL"
            | "TMP"
            | "TEMP"
            | "TMPDIR"
            | "CARGO_HOME"
            | "XDG_CONFIG_HOME"
            | "XDG_DATA_HOME"
            | "XDG_STATE_HOME"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_CONFIG_SYSTEM"
            | "GIT_CONFIG_NOSYSTEM"
            | "SSH_AUTH_SOCK"
    ) || name.starts_with("PROVENANT_")
        || ["TOKEN", "PASSWORD", "SECRET", "CREDENTIAL", "API_KEY"]
            .iter()
            .any(|marker| name.contains(marker))
}

pub const SECTION: DomainSection = DomainSection::new::<LanesSettings>(
    "lanes",
    |_| "user_skills = \"discover\"\nskill_stage_max_bytes = 16777216\n",
)
.with_fields(&[
    FieldMetadata::enumeration("user_skills", &["discover", "off"]),
    FieldMetadata::new("skill_stage_max_bytes", "int"),
    FieldMetadata::enumeration("projects.{project}.user_skills", &["discover", "off"]),
    FieldMetadata::new("projects.{project}.shared_paths", "array"),
    FieldMetadata::new("projects.{project}.read_paths", "array"),
    FieldMetadata::new("projects.{project}.grants", "array"),
    FieldMetadata::new("projects.{project}.exec_roots", "array"),
    FieldMetadata::new("projects.{project}.cache_env.{name}", "string"),
]);
