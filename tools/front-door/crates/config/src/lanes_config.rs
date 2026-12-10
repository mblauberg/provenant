//! The lanes domain: what the host declares for each project's lane access.
//! Its settings live here, below the binary, so the Git transport guard can
//! read the same declared writable paths that provider launch grants.
use crate::{DomainConfig, DomainSection, FieldMetadata, SectionError};
use provenant_records::UserSkillsMode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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
        Vec::new()
    }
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
]);
