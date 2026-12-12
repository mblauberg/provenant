//! Project-owned access additions. Resolve once on the host; use these same
//! facts for the compiled profile and the receipt.
use super::*;
use serde_json::{Value, json};

pub(super) struct Context<'a> {
    pub cwd: &'a Path,
    pub home: &'a Path,
    pub credential_roots: &'a provenant_core::CredentialRoots,
    pub lane_access: &'a provenant_records::LaneAccessReceipt,
    pub state_root: &'a Path,
    pub common_git: Option<&'a Path>,
    pub worktree_gitdir: Option<&'a Path>,
    pub writer: bool,
    pub settings: Option<&'a provenant_config::lanes_config::ProjectLanesConfig>,
    pub project: &'a str,
    pub policy: &'a provenant_records::policy::Policy,
}

/// The three declared project path lists, in the order they resolve: a read
/// path that a shared path already covers resolves to the shared grant.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Exec,
    Shared,
    Read,
}

impl Kind {
    fn field(self) -> &'static str {
        match self {
            Kind::Exec => "exec_roots",
            Kind::Shared => "shared_paths",
            Kind::Read => "read_paths",
        }
    }

    fn ignored_code(self) -> &'static str {
        match self {
            Kind::Exec => "exec_root_ignored",
            Kind::Shared => "shared_path_ignored",
            Kind::Read => "read_path_ignored",
        }
    }
}

/// A read-only entry follows no link in its final component, and a
/// checkout-relative entry's parent links must stay inside the checkout.
fn refuse_links(entry: &Path, primary: &Path, home: &Path) -> Result<(), &'static str> {
    let home_relative = entry.strip_prefix("~").ok();
    let path = home_relative.map_or_else(|| primary.join(entry), |relative| home.join(relative));
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("symlink");
    }
    if home_relative.is_none()
        && !entry.is_absolute()
        && std::fs::canonicalize(&path).is_ok_and(|real| !real.starts_with(primary))
    {
        return Err("outside_primary_checkout");
    }
    Ok(())
}

fn overlaps(root: &Path, other: &Path) -> bool {
    root.starts_with(other) || other.starts_with(root)
}

fn agent_configuration_overlaps(path: &Path, primary: &Path) -> Vec<(PathBuf, String)> {
    provenant_core::PROJECT_AGENT_CONFIG_DIRECTORIES
        .iter()
        .copied()
        .filter_map(|name| {
            let config = primary.join(name);
            (overlaps(path, &config) && std::fs::symlink_metadata(&config).is_ok()).then(|| {
                (
                    config,
                    format!("project-local agent configuration ({name})"),
                )
            })
        })
        .collect()
}

fn credential_source(
    entry: &Path,
    exec: bool,
    primary: &Path,
    context: &Context<'_>,
) -> Option<String> {
    let path = entry.strip_prefix("~").map_or_else(
        |_| primary.join(entry),
        |relative| context.home.join(relative),
    );
    let path = std::fs::canonicalize(path).ok()?;
    let scope = if path.is_dir() {
        provenant_core::CredentialScope::Subtree
    } else {
        provenant_core::CredentialScope::Exact
    };
    context
        .credential_roots
        .refusal(&path, scope, exec)
        .map(|root| root.source.clone())
}

fn resolve(
    entry: &Path,
    exec: bool,
    primary: &Path,
    context: &Context<'_>,
    plan: &ConfinedPlan,
) -> Result<PathGrant, &'static str> {
    if exec
        && (entry.is_absolute()
            || entry
                .components()
                .any(|c| c == std::path::Component::ParentDir))
    {
        return Err("outside_primary_checkout");
    }
    let path = if let Ok(relative) = entry.strip_prefix("~") {
        if exec {
            return Err("outside_primary_checkout");
        }
        context.home.join(relative)
    } else {
        primary.join(entry)
    };
    let path = std::fs::canonicalize(path).map_err(|_| "missing_or_unreadable")?;
    if exec && !path.starts_with(primary) {
        return Err("outside_primary_checkout");
    }
    if exec && !path.is_dir() {
        return Err("not_directory");
    }
    if path.components().any(|c| c.as_os_str() == ".git")
        || context.common_git.is_some_and(|git| overlaps(&path, git))
        || context
            .worktree_gitdir
            .is_some_and(|git| overlaps(&path, git))
    {
        return Err("git_directory");
    }
    if context.lane_access.access.is_isolated()
        && provenant_confinement::refuses_lane_root(&path, exec, context.credential_roots)
    {
        return Err("credential_root");
    }
    if plan
        .permissions()
        .protected_roots
        .iter()
        .any(|root| overlaps(&path, &root.path))
    {
        return Err("protected_path");
    }
    if !provenant_confinement::permissions::profile_path_representable(&path) {
        return Err("unrepresentable_path");
    }
    Ok(PathGrant {
        scope: if path.is_dir() {
            PathScope::Subtree
        } else {
            PathScope::Exact
        },
        path,
    })
}

pub(super) fn apply(
    spec: &mut provenant_providers::LaunchSpec,
    plan: &ConfinedPlan,
    context: Context<'_>,
) -> Result<Value, provenant_providers::ProviderError> {
    // Resolve against a copy of the current profile, then transfer only the
    // validated additions to the provider-owned requirements resolver.
    let mut candidate = provenant_confinement::permissions::ProviderProfile {
        spec: spec.profile.spec.clone(),
        observations: spec.profile.observations.clone(),
    };
    let read_start = candidate.spec.runtime_reads.len();
    let exec_start = candidate.spec.tool_exec_roots.len();
    let write_start = candidate.spec.tool_writes.len();
    let cwd = context.cwd;
    let receipt = apply_to(&mut spec.env, &mut candidate, plan, context);
    spec.set_project_requirements(
        candidate.spec.runtime_reads[read_start..].to_vec(),
        candidate.spec.tool_exec_roots[exec_start..].to_vec(),
        candidate.spec.tool_writes[write_start..].to_vec(),
        receipt,
    );
    spec.complete_tool_requirements(plan, cwd)?;
    Ok(spec
        .project_requirements_receipt()
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

fn apply_to(
    env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>,
    profile: &mut provenant_confinement::permissions::ProviderProfile,
    plan: &ConfinedPlan,
    context: Context<'_>,
) -> Value {
    let primary = context
        .common_git
        .filter(|git| git.file_name().is_some_and(|name| name == ".git"))
        .and_then(Path::parent)
        .unwrap_or(context.cwd);
    env.push((
        provenant_core::consumer_env::PRIMARY_CHECKOUT.into(),
        primary.as_os_str().to_owned(),
    ));
    // In-lane Provenant commands resolve their project from this binding;
    // a pinned read view is not a registered checkout.
    env.push((
        provenant_core::consumer_env::LANE_PROJECT.into(),
        context.project.into(),
    ));
    if let Some(gitdir) = context
        .worktree_gitdir
        .filter(|gitdir| context.writer || Some(*gitdir) != context.common_git)
    {
        env.push((
            provenant_core::consumer_env::WORKTREE_GITDIR.into(),
            gitdir.as_os_str().to_owned(),
        ));
        profile.spec.runtime_reads.push(PathGrant {
            path: gitdir.to_owned(),
            scope: PathScope::Subtree,
        });
    }
    let mut shared = Vec::new();
    let mut read = Vec::new();
    let mut exec = Vec::new();
    let mut cache_env = Vec::new();
    let mut warnings = Vec::new();
    if let Some(settings) = context.settings {
        // Exec roots must remain read-only, even when two settings overlap.
        for (kind, entries) in [
            (Kind::Exec, &settings.exec_roots),
            (Kind::Shared, &settings.shared_paths),
            (Kind::Read, &settings.read_paths),
        ] {
            let is_exec = kind == Kind::Exec;
            if !is_exec && !context.writer {
                continue;
            }
            let field = kind.field();
            for (index, entry) in entries.iter().enumerate() {
                let key = format!(
                    "domains.lanes.projects.{}.{field}[{index}]",
                    context.project
                );
                let linked = if kind == Kind::Read {
                    refuse_links(entry, primary, context.home)
                } else {
                    Ok(())
                };
                let result = linked
                    .and_then(|()| resolve(entry, is_exec, primary, &context, plan))
                    .and_then(|grant| {
                        if !is_exec {
                            let write = provenant_confinement::permissions::WriteGrant {
                                source: provenant_confinement::permissions::WriteSource::ToolWrite,
                                path: grant.path.clone(),
                                scope: grant.scope,
                            };
                            if !host_indexes_protected(
                                context.state_root,
                                std::slice::from_ref(&write),
                            ) {
                                return Err("host_state");
                            }
                        }
                        if !is_exec
                            && profile
                                .spec
                                .tool_exec_roots
                                .iter()
                                .any(|root| overlaps(&grant.path, &root.path))
                        {
                            return Err("executable_root");
                        }
                        if is_exec
                            && provenant_confinement::write_grants(plan.permissions(), profile)
                                .iter()
                                .any(|root| overlaps(&grant.path, &root.path))
                        {
                            return Err("writable_root");
                        }
                        Ok(grant)
                    });
                match result {
                    Ok(grant) => {
                        let receipt = context.lane_access;
                        if !receipt.access.is_isolated()
                            && let Some(root) = context.credential_roots.refusal(&grant.path, if grant.scope == PathScope::Subtree { provenant_core::CredentialScope::Subtree } else { provenant_core::CredentialScope::Exact }, is_exec)
                            && let provenant_records::policy::Effect::Warn(warning) = context.policy.check(
                                "PROJECT_PATHS_CREDENTIAL_NONE",
                                provenant_records::policy::Facts::violation(format!("configured project path {} overlaps credential root {} (declaration: {}; lanes.access={}, source: {})", grant.path.display(), root.path.display(), root.source, receipt.access.as_str(), receipt.source.as_str())),
                            )
                        {
                            warnings.push(json!({"code": "project_credential_overlap", "policy_code": "PROJECT_PATHS_CREDENTIAL_NONE", "key": key, "path": grant.path.to_string_lossy(), "policy_message": warning.message}));
                        }
                        for (config, source) in agent_configuration_overlaps(&grant.path, primary) {
                            warnings.push(json!({
                                "code": "project_agent_configuration_overlap",
                                "source": source,
                                "key": key,
                                "path": config.to_string_lossy(),
                            }));
                        }
                        let mut record =
                            json!({"path": grant.path.to_string_lossy(), "source": key});
                        match kind {
                            Kind::Exec => {
                                profile.spec.runtime_reads.push(grant.clone());
                                profile.spec.tool_exec_roots.push(grant);
                                exec.push(record);
                            }
                            Kind::Shared => {
                                profile.spec.tool_writes.push(grant);
                                shared.push(record);
                            }
                            Kind::Read => {
                                // A path already writable is read through that grant.
                                if profile.spec.tool_writes.iter().any(|write| {
                                    write.path == grant.path
                                        || (write.scope == PathScope::Subtree
                                            && grant.path.starts_with(&write.path))
                                }) {
                                    record["covered_by"] = json!("shared_paths");
                                } else {
                                    profile.spec.runtime_reads.push(grant);
                                }
                                read.push(record);
                            }
                        }
                    }
                    Err(reason) => {
                        if let provenant_records::policy::Effect::Warn(warning) =
                            context.policy.check(
                                "PROJECT_PATHS_RESOLVE_NONE",
                                provenant_records::policy::Facts::violation(format!(
                                    "configured project path {key} was omitted: {reason}"
                                )),
                            )
                        {
                            warnings.push(json!({
                                "code": kind.ignored_code(),
                                "policy_code": "PROJECT_PATHS_RESOLVE_NONE",
                                "source": format!("{:?}", context.policy.rule("PROJECT_PATHS_RESOLVE_NONE").source),
                                "key": key,
                                "reason": reason,
                                "policy_message": warning.message,
                                "credential_source": (reason == "credential_root")
                                    .then(|| credential_source(entry, is_exec, primary, &context))
                                    .flatten(),
                                "path": entry.to_string_lossy(),
                            }));
                        }
                    }
                }
            }
        }
        for (name, value) in &settings.cache_env {
            let key = format!(
                "domains.lanes.projects.{}.cache_env.{name}",
                context.project
            );
            let result =
                resolve(Path::new(value), false, primary, &context, plan).and_then(|grant| {
                    if grant.scope != PathScope::Subtree {
                        return Err("not_directory");
                    }
                    let write = provenant_confinement::permissions::WriteGrant {
                        source: provenant_confinement::permissions::WriteSource::ToolWrite,
                        path: grant.path.clone(),
                        scope: grant.scope,
                    };
                    if !host_indexes_protected(context.state_root, std::slice::from_ref(&write)) {
                        return Err("host_state");
                    }
                    if profile
                        .spec
                        .tool_exec_roots
                        .iter()
                        .any(|root| overlaps(&grant.path, &root.path))
                    {
                        return Err("executable_root");
                    }
                    Ok(grant)
                });
            match result {
                Ok(grant) => {
                    if !profile.spec.tool_writes.iter().any(|existing| {
                        existing.path == grant.path
                            || (existing.scope == PathScope::Subtree
                                && grant.path.starts_with(&existing.path))
                    }) {
                        profile.spec.tool_writes.push(grant.clone());
                    }
                    profile.spec.runtime_reads.push(grant.clone());
                    profile.spec.tool_exec_roots.push(grant.clone());
                    cache_env.push(json!({
                        "name": name,
                        "path": grant.path.to_string_lossy(),
                        "source": key,
                    }));
                }
                Err(reason) => {
                    if let provenant_records::policy::Effect::Warn(warning) = context.policy.check(
                        "PROJECT_PATHS_RESOLVE_NONE",
                        provenant_records::policy::Facts::violation(format!(
                            "configured cache path {key} was omitted: {reason}"
                        )),
                    ) {
                        warnings.push(json!({
                            "code": "cache_env_ignored",
                            "policy_code": "PROJECT_PATHS_RESOLVE_NONE",
                            "source": format!("{:?}", context.policy.rule("PROJECT_PATHS_RESOLVE_NONE").source),
                            "key": key,
                            "reason": reason,
                            "policy_message": warning.message,
                            "path": value,
                        }));
                    }
                }
            }
        }
    }
    json!({"shared_paths": shared, "read_paths": read, "exec_roots": exec, "cache_env": cache_env, "warnings": warnings})
}

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_confinement::permissions::{NetworkAccess, ProviderProfile, ProviderProfileSpec};

    fn warnings_include_external_path(record: &Value, home: &Path) -> bool {
        record["warnings"].as_array().is_some_and(|warnings| {
            warnings
                .iter()
                .any(|warning| warning["path"] == home.to_string_lossy().as_ref())
        })
    }

    #[test]
    fn project_paths_are_resolved_once_and_receipt_matches_applied_grants()
    -> Result<(), Box<dyn std::error::Error>> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let primary = root.join("repo");
        let home = root.join("home");
        let common = primary.join(".git");
        let admin = common.join("worktrees/writer");
        let cwd = primary.join(".worktrees/writer");
        for path in [
            &home,
            &admin,
            &cwd,
            &primary.join(".claude"),
            &primary.join("shared/locks"),
            &primary.join("vendor-tools"),
            &primary.join(".ssh"),
            &primary.join("protected"),
            &home.join(".ssh"),
            &home.join("shared"),
        ] {
            std::fs::create_dir_all(path)?;
        }
        std::os::unix::fs::symlink(home.join("shared"), primary.join("escape"))?;
        let credential_roots = provenant_core::CredentialRoots::for_home(&home);
        let grant = |path: PathBuf| PathGrant {
            path,
            scope: PathScope::Subtree,
        };
        let plan = ConfinedPlan::new(PlanRequest {
            policy: provenant_records::policy::Policy::default(),
            scope: WorkScope::Project(ProjectId::from_bytes([1; 16])),
            codex: CodexPolicy::Clean,
            extensions: ExtensionPolicy::Deny,
            agy_state: None,
            permissions: PlanPermissions {
                credential_roots: credential_roots.clone(),
                policy: None,
                mode: AccessMode::ReadOnly,
                read_only: None,
                scratch: grant(root.join("scratch")),
                private_state: Some(grant(root.join("private"))),
                read_roots: vec![grant(cwd.clone())],
                protected_roots: vec![grant(primary.join("protected"))],
                secret_roots: vec![],
                selected_authentication: None,
                include_continuation: false,
                write_roots: vec![],
                network: NetworkAccess::Provider,
                nested_confinement: false,
            },
        })?;
        let settings = provenant_config::lanes_config::ProjectLanesConfig {
            shared_paths: vec![
                ".claude".into(),
                "shared/locks".into(),
                "~/shared".into(),
                ".git".into(),
                "~/.ssh".into(),
                "missing".into(),
                "vendor-tools".into(),
            ],
            exec_roots: vec![
                "vendor-tools".into(),
                "../home".into(),
                home.clone(),
                "escape".into(),
                "missing".into(),
                ".ssh".into(),
                "protected".into(),
            ],
            ..Default::default()
        };
        for writer in [false, true] {
            let mut permissions = plan.permissions().clone();
            if writer {
                permissions.mode = AccessMode::WorktreeWrite(Box::new(serde_json::from_value(
                    json!({
                        "git_grants_digest": vec![7_u8; 32], "publishing": false,
                        "common_git_dir": common, "git_state": {"path": root.join("git-state"), "scope": "subtree"}
                    }),
                )?));
            }
            let mode_plan = ConfinedPlan::new(PlanRequest {
                policy: provenant_records::policy::Policy::default(),
                scope: WorkScope::Project(ProjectId::from_bytes([2; 16])),
                codex: CodexPolicy::Clean,
                extensions: ExtensionPolicy::Deny,
                agy_state: None,
                permissions,
            })?;
            let mut profile = ProviderProfile {
                spec: ProviderProfileSpec::default(),
                observations: Default::default(),
            };
            let mut env = Vec::new();
            let record = apply_to(
                &mut env,
                &mut profile,
                &mode_plan,
                Context {
                    cwd: &cwd,
                    home: &home,
                    credential_roots: &credential_roots,
                    lane_access: &provenant_records::LaneAccessReceipt {
                        access: provenant_records::LaneAccess::Isolated,
                        source: provenant_records::Layer::Default,
                        key: "lanes.access".into(),
                        extra: Default::default(),
                    },
                    state_root: &root.join("state"),
                    common_git: Some(&common),
                    worktree_gitdir: Some(&admin),
                    writer,
                    settings: Some(&settings),
                    project: "example",
                    policy: &provenant_records::policy::Policy::default(),
                },
            );
            assert_eq!(
                profile.spec.tool_exec_roots,
                [
                    grant(primary.join("vendor-tools")),
                    grant(primary.join(".ssh"))
                ]
            );
            assert_eq!(
                record["exec_roots"][0]["path"],
                primary.join("vendor-tools").to_string_lossy().as_ref()
            );
            assert_eq!(!profile.spec.tool_writes.is_empty(), writer);
            assert_eq!(
                record["shared_paths"].as_array().ok_or("array")?.len(),
                profile.spec.tool_writes.len()
            );
            assert!(env.contains(&(
                provenant_core::consumer_env::PRIMARY_CHECKOUT.into(),
                primary.as_os_str().to_owned()
            )));
            assert!(env.contains(&(
                provenant_core::consumer_env::LANE_PROJECT.into(),
                "example".into()
            )));
            assert!(env.contains(&(
                provenant_core::consumer_env::WORKTREE_GITDIR.into(),
                admin.as_os_str().to_owned()
            )));
            assert!(profile.spec.runtime_reads.contains(&grant(admin.clone())));
            let serialized = serde_json::to_string(&record)?;
            assert!(serialized.contains(root.to_str().ok_or("utf8")?));
            if writer {
                assert!(
                    record["shared_paths"]
                        .as_array()
                        .ok_or("array")?
                        .iter()
                        .any(
                            |entry| entry["path"] == home.join("shared").to_string_lossy().as_ref()
                        )
                );
            }
            assert!(warnings_include_external_path(&record, &home));
            let warnings = record["warnings"].as_array().ok_or("warnings")?;
            if writer {
                assert!(warnings.iter().any(|warning| {
                    warning["code"] == "project_agent_configuration_overlap"
                        && warning["source"] == "project-local agent configuration (.claude)"
                        && warning["path"] == primary.join(".claude").to_string_lossy().as_ref()
                }));
                assert!(
                    profile
                        .spec
                        .tool_writes
                        .iter()
                        .any(|grant| grant.path == primary.join(".claude"))
                );
            }
            for (index, reason) in [
                (1, "outside_primary_checkout"),
                (2, "outside_primary_checkout"),
                (3, "outside_primary_checkout"),
                (4, "missing_or_unreadable"),
                (6, "protected_path"),
            ] {
                assert!(warnings.iter().any(|warning| warning["key"]
                    == format!("domains.lanes.projects.example.exec_roots[{index}]")
                    && warning["reason"] == reason
                    && warning["code"] == "exec_root_ignored"));
            }
            // Shared paths are write grants; a read-only lane evaluates none.
            let credential_warning = warnings
                .iter()
                .find(|warning| warning["key"] == "domains.lanes.projects.example.shared_paths[4]");
            assert_eq!(credential_warning.is_some(), writer);
            if let Some(credential_warning) = credential_warning {
                let declared_source = credential_roots
                    .entries()
                    .iter()
                    .find(|entry| entry.path == home.join(".ssh"))
                    .map(|entry| entry.source.as_str())
                    .ok_or("SSH credential declaration")?;
                assert_eq!(credential_warning["credential_source"], declared_source);
                let receipt = provenant_records::LaneAccessReceipt {
                    access: provenant_records::LaneAccess::Host,
                    source: provenant_records::Layer::Default,
                    key: "lanes.access".into(),
                    extra: Default::default(),
                };
                let mut host_profile = ProviderProfile {
                    spec: ProviderProfileSpec::default(),
                    observations: Default::default(),
                };
                let record = apply_to(
                    &mut Vec::new(),
                    &mut host_profile,
                    &mode_plan,
                    Context {
                        cwd: &cwd,
                        home: &home,
                        credential_roots: &credential_roots,
                        lane_access: &receipt,
                        state_root: &root.join("state"),
                        common_git: Some(&common),
                        worktree_gitdir: Some(&admin),
                        writer,
                        settings: Some(&settings),
                        project: "example",
                        policy: &provenant_records::policy::Policy::default(),
                    },
                );
                assert!(
                    host_profile
                        .spec
                        .tool_writes
                        .contains(&grant(home.join(".ssh")))
                );
                let warning = record["warnings"]
                    .as_array()
                    .ok_or("warnings")?
                    .iter()
                    .find(|warning| warning["code"] == "project_credential_overlap")
                    .ok_or("host warning")?;
                let message = warning["policy_message"]
                    .as_str()
                    .ok_or("warning message")?;
                assert!(
                    message.contains("lanes.access=host")
                        && message.contains("source: default")
                        && message.contains(home.join(".ssh").to_str().ok_or("path")?)
                );
            }
            assert!(
                profile
                    .spec
                    .runtime_reads
                    .contains(&grant(primary.join("vendor-tools")))
            );
            assert!(
                profile
                    .spec
                    .tool_writes
                    .iter()
                    .all(|write| !overlaps(&write.path, &primary.join("vendor-tools")))
            );
            for warning in warnings {
                assert!(
                    warning["key"]
                        .as_str()
                        .ok_or("key")?
                        .starts_with("domains.lanes.projects.example.")
                );
            }
            if writer {
                let shared_warnings: Vec<_> = warnings
                    .iter()
                    .filter(|warning| {
                        warning["key"]
                            .as_str()
                            .is_some_and(|key| key.contains(".shared_paths["))
                            && warning["code"] == "shared_path_ignored"
                    })
                    .collect();
                assert!(
                    shared_warnings
                        .iter()
                        .all(|warning| warning["code"] == "shared_path_ignored")
                );
                let reasons: Vec<_> = shared_warnings
                    .iter()
                    .filter_map(|warning| warning["reason"].as_str())
                    .collect();
                assert!(reasons.contains(&"git_directory"));
                assert!(reasons.contains(&"credential_root"));
                assert!(reasons.contains(&"missing_or_unreadable"));
                assert!(reasons.contains(&"executable_root"));
            }
        }
        let mut env = Vec::new();
        let mut profile = ProviderProfile {
            spec: ProviderProfileSpec::default(),
            observations: Default::default(),
        };
        apply_to(
            &mut env,
            &mut profile,
            &plan,
            Context {
                cwd: &primary,
                home: &home,
                credential_roots: &provenant_core::CredentialRoots::for_home(&home),
                lane_access: &provenant_records::LaneAccessReceipt {
                    access: provenant_records::LaneAccess::Isolated,
                    source: provenant_records::Layer::Default,
                    key: "lanes.access".into(),
                    extra: Default::default(),
                },
                state_root: &root.join("state"),
                common_git: Some(&common),
                worktree_gitdir: Some(&common),
                writer: false,
                settings: None,
                project: "example",
                policy: &provenant_records::policy::Policy::default(),
            },
        );
        assert!(
            !env.iter()
                .any(|(key, _)| key == provenant_core::consumer_env::WORKTREE_GITDIR)
        );
        assert!(!profile.spec.runtime_reads.contains(&grant(common.clone())));
        Ok(())
    }
    #[test]
    fn exec_roots_reject_files_and_overlapping_writes_in_both_modes()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let primary = root.join("repo");
        let home = root.join("home");
        let common = primary.join(".git");
        let tool = primary.join("vendor-tools");
        for dir in [&home, &common, &tool] {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(primary.join("file"), b"not a directory")?;
        let grant = |path| PathGrant {
            path,
            scope: PathScope::Subtree,
        };
        let plan = ConfinedPlan::new(PlanRequest {
            policy: provenant_records::policy::Policy::default(),
            scope: WorkScope::Project(ProjectId::from_bytes([2; 16])),
            codex: CodexPolicy::Clean,
            extensions: ExtensionPolicy::Deny,
            agy_state: None,
            permissions: PlanPermissions {
                credential_roots: provenant_core::CredentialRoots::for_home(&home),
                policy: None,
                mode: AccessMode::ReadOnly,
                read_only: None,
                scratch: grant(root.join("scratch")),
                private_state: None,
                read_roots: vec![],
                protected_roots: vec![],
                secret_roots: vec![],
                selected_authentication: None,
                include_continuation: false,
                write_roots: vec![],
                network: NetworkAccess::Provider,
                nested_confinement: false,
            },
        })?;
        let settings = provenant_config::lanes_config::ProjectLanesConfig {
            exec_roots: vec!["vendor-tools".into(), "file".into()],
            ..Default::default()
        };
        for writer in [false, true] {
            let mut permissions = plan.permissions().clone();
            if writer {
                permissions.mode = AccessMode::WorktreeWrite(Box::new(serde_json::from_value(
                    json!({
                        "git_grants_digest": vec![7_u8; 32], "publishing": false,
                        "common_git_dir": common, "git_state": {"path": root.join("git-state"), "scope": "subtree"}
                    }),
                )?));
            }
            let mode_plan = ConfinedPlan::new(PlanRequest {
                policy: provenant_records::policy::Policy::default(),
                scope: WorkScope::Project(ProjectId::from_bytes([2; 16])),
                codex: CodexPolicy::Clean,
                extensions: ExtensionPolicy::Deny,
                agy_state: None,
                permissions,
            })?;
            let mut profile = ProviderProfile {
                spec: ProviderProfileSpec {
                    tool_writes: vec![grant(tool.clone())],
                    ..Default::default()
                },
                observations: Default::default(),
            };
            let receipt = apply_to(
                &mut Vec::new(),
                &mut profile,
                &mode_plan,
                Context {
                    cwd: &primary,
                    home: &home,
                    credential_roots: &provenant_core::CredentialRoots::for_home(&home),
                    lane_access: &provenant_records::LaneAccessReceipt {
                        access: provenant_records::LaneAccess::Isolated,
                        source: provenant_records::Layer::Default,
                        key: "lanes.access".into(),
                        extra: Default::default(),
                    },
                    state_root: &root,
                    common_git: Some(&common),
                    worktree_gitdir: None,
                    writer,
                    settings: Some(&settings),
                    project: "example",
                    policy: &provenant_records::policy::Policy::default(),
                },
            );
            assert!(profile.spec.tool_exec_roots.is_empty());
            let warnings = receipt["warnings"].as_array().ok_or("warnings")?;
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning["reason"] == "writable_root")
            );
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning["reason"] == "not_directory")
            );
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn exec_roots_omit_unrepresentable_canonical_targets() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::ffi::OsStringExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let primary = root.join("repo");
        let home = root.join("home");
        std::fs::create_dir_all(&primary)?;
        std::fs::create_dir_all(&home)?;
        let target = primary.join(std::ffi::OsString::from_vec(b"tools-\xff".to_vec()));
        std::fs::create_dir(&target)?;
        std::os::unix::fs::symlink(&target, primary.join("tools-link"))?;
        let grant = |path| PathGrant {
            path,
            scope: PathScope::Subtree,
        };
        let plan = ConfinedPlan::new(PlanRequest {
            policy: provenant_records::policy::Policy::default(),
            scope: WorkScope::Project(ProjectId::from_bytes([2; 16])),
            codex: CodexPolicy::Clean,
            extensions: ExtensionPolicy::Deny,
            agy_state: None,
            permissions: PlanPermissions {
                credential_roots: provenant_core::CredentialRoots::for_home(&home),
                policy: None,
                mode: AccessMode::ReadOnly,
                read_only: None,
                scratch: grant(root.join("scratch")),
                private_state: None,
                read_roots: vec![],
                protected_roots: vec![],
                secret_roots: vec![],
                selected_authentication: None,
                include_continuation: false,
                write_roots: vec![],
                network: NetworkAccess::Provider,
                nested_confinement: false,
            },
        })?;
        let settings = provenant_config::lanes_config::ProjectLanesConfig {
            exec_roots: vec!["tools-link".into()],
            ..Default::default()
        };
        let mut profile = ProviderProfile {
            spec: ProviderProfileSpec::default(),
            observations: Default::default(),
        };
        let receipt = apply_to(
            &mut Vec::new(),
            &mut profile,
            &plan,
            Context {
                cwd: &primary,
                home: &home,
                credential_roots: &provenant_core::CredentialRoots::for_home(&home),
                lane_access: &provenant_records::LaneAccessReceipt {
                    access: provenant_records::LaneAccess::Isolated,
                    source: provenant_records::Layer::Default,
                    key: "lanes.access".into(),
                    extra: Default::default(),
                },
                state_root: &root,
                common_git: None,
                worktree_gitdir: None,
                writer: false,
                settings: Some(&settings),
                project: "example",
                policy: &provenant_records::policy::Policy::default(),
            },
        );
        assert!(profile.spec.tool_exec_roots.is_empty());
        assert_eq!(receipt["warnings"][0]["reason"], "unrepresentable_path");
        assert_eq!(
            receipt["warnings"][0]["key"],
            "domains.lanes.projects.example.exec_roots[0]"
        );
        Ok(())
    }

    #[test]
    fn read_paths_grant_writers_reads_only_and_refuse_links()
    -> Result<(), Box<dyn std::error::Error>> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let primary = root.join("repo");
        let home = root.join("home");
        let common = primary.join(".git");
        let admin = common.join("worktrees/writer");
        let cwd = primary.join(".worktrees/writer");
        for path in [
            &home,
            &admin,
            &cwd,
            &primary.join("host-scripts"),
            &primary.join("both"),
            &root.join("outside"),
        ] {
            std::fs::create_dir_all(path)?;
        }
        // A final-component link is refused even inside the checkout, and a
        // link out of it is refused the same way.
        std::os::unix::fs::symlink(primary.join("host-scripts"), primary.join("linked"))?;
        std::os::unix::fs::symlink(root.join("outside"), primary.join("escape"))?;
        let credential_roots = provenant_core::CredentialRoots::for_home(&home);
        let grant = |path: PathBuf| PathGrant {
            path,
            scope: PathScope::Subtree,
        };
        let settings = provenant_config::lanes_config::ProjectLanesConfig {
            shared_paths: vec!["both".into()],
            read_paths: vec![
                "host-scripts".into(),
                "both".into(),
                "linked".into(),
                "escape".into(),
                "missing".into(),
            ],
            ..Default::default()
        };
        for writer in [false, true] {
            let mode = if writer {
                AccessMode::WorktreeWrite(Box::new(serde_json::from_value(json!({
                    "git_grants_digest": vec![7_u8; 32], "publishing": false,
                    "common_git_dir": common, "git_state": {"path": root.join("git-state"), "scope": "subtree"}
                }))?))
            } else {
                AccessMode::ReadOnly
            };
            let plan = ConfinedPlan::new(PlanRequest {
                policy: provenant_records::policy::Policy::default(),
                scope: WorkScope::Project(ProjectId::from_bytes([3; 16])),
                codex: CodexPolicy::Clean,
                extensions: ExtensionPolicy::Deny,
                agy_state: None,
                permissions: PlanPermissions {
                    credential_roots: credential_roots.clone(),
                    policy: None,
                    mode,
                    read_only: None,
                    scratch: grant(root.join("scratch")),
                    private_state: Some(grant(root.join("private"))),
                    read_roots: vec![grant(cwd.clone())],
                    protected_roots: vec![],
                    secret_roots: vec![],
                    selected_authentication: None,
                    include_continuation: false,
                    write_roots: vec![],
                    network: NetworkAccess::Provider,
                    nested_confinement: false,
                },
            })?;
            let mut profile = ProviderProfile {
                spec: ProviderProfileSpec::default(),
                observations: Default::default(),
            };
            let record = apply_to(
                &mut Vec::new(),
                &mut profile,
                &plan,
                Context {
                    cwd: &cwd,
                    home: &home,
                    credential_roots: &credential_roots,
                    lane_access: &provenant_records::LaneAccessReceipt {
                        access: provenant_records::LaneAccess::Isolated,
                        source: provenant_records::Layer::Default,
                        key: "lanes.access".into(),
                        extra: Default::default(),
                    },
                    state_root: &root.join("state"),
                    common_git: Some(&common),
                    worktree_gitdir: Some(&admin),
                    writer,
                    settings: Some(&settings),
                    project: "example",
                    policy: &provenant_records::policy::Policy::default(),
                },
            );
            let scripts = grant(primary.join("host-scripts"));
            if !writer {
                // Read-only lanes receive no declared path of either kind.
                assert!(!profile.spec.runtime_reads.contains(&scripts));
                assert!(profile.spec.tool_writes.is_empty());
                assert!(record["read_paths"].as_array().ok_or("array")?.is_empty());
                continue;
            }
            // Readable, never writable.
            assert!(profile.spec.runtime_reads.contains(&scripts));
            assert!(
                profile
                    .spec
                    .tool_writes
                    .iter()
                    .all(|write| !overlaps(&write.path, &scripts.path))
            );
            // An entry in both lists resolves to the shared_paths grant alone.
            assert_eq!(profile.spec.tool_writes, [grant(primary.join("both"))]);
            assert!(
                !profile
                    .spec
                    .runtime_reads
                    .contains(&grant(primary.join("both")))
            );
            let reads = record["read_paths"].as_array().ok_or("array")?;
            assert_eq!(reads.len(), 2);
            assert_eq!(
                reads[0]["source"],
                "domains.lanes.projects.example.read_paths[0]"
            );
            assert!(reads[0].get("covered_by").is_none());
            assert_eq!(reads[1]["covered_by"], "shared_paths");
            // Links and missing paths are omitted with a warning naming the key.
            for (index, reason) in [(2, "symlink"), (3, "symlink"), (4, "missing_or_unreadable")] {
                let key = format!("domains.lanes.projects.example.read_paths[{index}]");
                assert!(
                    record["warnings"]
                        .as_array()
                        .ok_or("array")?
                        .iter()
                        .any(|warning| {
                            warning["key"] == key.as_str()
                                && warning["code"] == "read_path_ignored"
                                && warning["reason"] == reason
                        }),
                    "{key}: {record}"
                );
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn exec_roots_native_read_exec_and_deny_write_in_both_modes()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_confinement::permissions::{
            BackendContext, WorktreeWriteAuthority, system_backend,
        };
        use provenant_os::exec::{
            ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let primary = root.join("repo");
        let home = root.join("home");
        let common = primary.join(".git");
        let tools = primary.join("vendor-tools");
        let scratch = root.join("scratch");
        for path in [&home, &common, &tools, &scratch] {
            std::fs::create_dir_all(path)?;
        }
        let script = tools.join("tool");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let executor = SystemExecutor::new(2)?;
        let cancel = provenant_core::CancelToken::new();
        if let Err(error) = system_backend(&BackendContext {
            executor: &executor,
            cancel: &cancel,
            env: &[],
        }) {
            provenant_test_support::skip_sandbox_dependent_test(format!(
                "native sandbox unavailable: {error}"
            ))?;
            return Ok(());
        }
        let grant = |path| PathGrant {
            path,
            scope: PathScope::Subtree,
        };
        let settings = provenant_config::lanes_config::ProjectLanesConfig {
            exec_roots: vec!["vendor-tools".into()],
            ..Default::default()
        };
        let state = root.join("state");
        let mut mandatory =
            provenant_confinement::permissions::MandatoryRoots::new(&home, &state, &primary)?;
        // The host keeps the primary checkout immutable; the configured
        // executable root must not widen that authority in either mode.
        mandatory.add_protected(grant(primary.clone()))?;
        let host_policy = provenant_confinement::run_config::RunConfig::default()
            .policy_for_launch(&state, mandatory);
        for writer in [false, true] {
            let mode = if writer {
                AccessMode::WorktreeWrite(Box::new(
                    serde_json::from_value::<WorktreeWriteAuthority>(json!({
                        "git_grants_digest": vec![7_u8; 32], "publishing": false,
                        "common_git_dir": common, "git_state": {"path": scratch.join("git-state"), "scope": "subtree"}
                    }))?,
                ))
            } else {
                AccessMode::ReadOnly
            };
            let plan = ConfinedPlan::new(PlanRequest {
                policy: provenant_records::policy::Policy::default(),
                scope: WorkScope::Project(ProjectId::from_bytes([3; 16])),
                codex: CodexPolicy::Clean,
                extensions: ExtensionPolicy::Deny,
                agy_state: None,
                permissions: PlanPermissions {
                    credential_roots: provenant_core::CredentialRoots::for_home(&home),
                    policy: Some(host_policy.clone()),
                    mode,
                    read_only: None,
                    scratch: grant(scratch.clone()),
                    private_state: None,
                    read_roots: vec![],
                    protected_roots: vec![],
                    secret_roots: vec![],
                    selected_authentication: None,
                    include_continuation: false,
                    write_roots: vec![],
                    network: NetworkAccess::Provider,
                    nested_confinement: false,
                },
            })?;
            let mut profile = ProviderProfile {
                spec: ProviderProfileSpec {
                    allow_process_fork: true,
                    tool_exec_roots: vec![grant("/bin".into()), grant("/usr/bin".into())],
                    ..Default::default()
                },
                observations: Default::default(),
            };
            let receipt = apply_to(
                &mut Vec::new(),
                &mut profile,
                &plan,
                Context {
                    cwd: &primary,
                    home: &home,
                    credential_roots: &provenant_core::CredentialRoots::for_home(&home),
                    lane_access: &provenant_records::LaneAccessReceipt {
                        access: provenant_records::LaneAccess::Isolated,
                        source: provenant_records::Layer::Default,
                        key: "lanes.access".into(),
                        extra: Default::default(),
                    },
                    state_root: &root,
                    common_git: Some(&common),
                    worktree_gitdir: None,
                    writer,
                    settings: Some(&settings),
                    project: "example",
                    policy: &provenant_records::policy::Policy::default(),
                },
            );
            assert_eq!(receipt["exec_roots"].as_array().ok_or("roots")?.len(), 1);
            let sbpl = provenant_confinement::permissions::snapshot::render(
                plan.permissions(),
                &profile,
                &home,
            )?;
            let argv = [
                "/usr/bin/sandbox-exec".into(),
                "-p".into(),
                sbpl.into(),
                "/bin/sh".into(),
                "-c".into(),
                r#"test -r "$1" && "$1" && ! /usr/bin/touch "$2""#.into(),
                "probe".into(),
                script.as_os_str().to_owned(),
                tools.join("write-probe").into_os_string(),
            ];
            let mut options = ExecOptions::new(&argv, &root, Duration::from_secs(10));
            options.stderr = StreamPolicy::Capture { limit: 2048 };
            let result = executor.execute(options)?;
            assert_eq!(
                result.termination,
                Termination::Exit(0),
                "writer={writer}, writable={}, stderr={}",
                tools.join("write-probe").exists(),
                String::from_utf8_lossy(&result.stderr.bytes)
            );
            assert!(!tools.join("write-probe").exists());
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn configured_shared_path_allows_lane_lock_contended_by_host() -> Result<(), String> {
        provenant_test_support::skip_sandbox_dependent_test(
            "native Seatbelt lock contention requires macOS",
        )
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn configured_shared_path_allows_lane_lock_contended_by_host()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_confinement::permissions::{
            BackendContext, WorktreeWriteAuthority, system_backend,
        };
        use provenant_os::exec::{
            ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination,
        };
        use std::ffi::OsString;
        use std::time::Duration;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let primary = root.join("repo");
        let home = root.join("home");
        let common = primary.join(".git");
        let admin = common.join("worktrees/writer");
        let cwd = root.join("writer");
        let shared = primary.join("shared/locks");
        let scratch = root.join("scratch");
        let state = root.join("state");
        for path in [&home, &admin, &cwd, &shared, &scratch, &state] {
            std::fs::create_dir_all(path)?;
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        let executor = SystemExecutor::new(2)?;
        let cancel = provenant_core::CancelToken::new();
        let env: Vec<(OsString, OsString)> = Vec::new();
        if let Err(error) = system_backend(&BackendContext {
            executor: &executor,
            cancel: &cancel,
            env: &env,
        }) {
            provenant_test_support::skip_sandbox_dependent_test(format!(
                "native sandbox unavailable: {error}"
            ))?;
            return Ok(());
        }
        let mut roots = provenant_core::RootInputs::new(home.clone(), primary.clone());
        roots.state_dir = Some(state.clone());
        let roots = roots.resolve(&provenant_os::fs::SystemPathResolver)?;
        std::fs::write(
            state.join("config.toml"),
            "schema_version = 1\n[domains.lanes.projects.example]\nshared_paths = ['shared/locks']\n",
        )?;
        let config = crate::config_reads::read_for(&roots, "run")?;
        let settings = config
            .domains
            .lanes
            .projects
            .get("example")
            .ok_or("project settings")?;
        let grant = |path: PathBuf| PathGrant {
            path,
            scope: PathScope::Subtree,
        };
        let plan = ConfinedPlan::new(PlanRequest {
            policy: provenant_records::policy::Policy::default(),
            scope: WorkScope::Project(ProjectId::from_bytes([1; 16])),
            codex: CodexPolicy::Clean,
            extensions: ExtensionPolicy::Deny,
            agy_state: None,
            permissions: PlanPermissions {
                credential_roots: provenant_core::CredentialRoots::for_home(&home),
                policy: None,
                mode: AccessMode::WorktreeWrite(Box::new(serde_json::from_value::<
                    WorktreeWriteAuthority,
                >(json!({
                    "git_grants_digest": vec![7_u8; 32], "publishing": false,
                    "common_git_dir": common, "git_state": {"path": scratch.join("git-state"), "scope": "subtree"}
                }))?)),
                read_only: None,
                scratch: grant(scratch.clone()),
                private_state: None,
                read_roots: vec![grant(cwd.clone())],
                protected_roots: vec![],
                secret_roots: vec![],
                selected_authentication: None,
                include_continuation: false,
                write_roots: vec![],
                network: NetworkAccess::Provider,
                nested_confinement: false,
            },
        })?;
        let mut profile = ProviderProfile {
            spec: ProviderProfileSpec {
                allow_process_fork: true,
                tool_exec_roots: vec![grant("/usr/bin".into()), grant("/bin".into())],
                ..Default::default()
            },
            observations: Default::default(),
        };
        let record = apply_to(
            &mut Vec::new(),
            &mut profile,
            &plan,
            Context {
                cwd: &cwd,
                home: &home,
                credential_roots: &provenant_core::CredentialRoots::for_home(&home),
                lane_access: &provenant_records::LaneAccessReceipt {
                    access: provenant_records::LaneAccess::Isolated,
                    source: provenant_records::Layer::Default,
                    key: "lanes.access".into(),
                    extra: Default::default(),
                },
                state_root: &state,
                common_git: Some(&common),
                worktree_gitdir: Some(&admin),
                writer: true,
                settings: Some(settings),
                project: "example",
                policy: &provenant_records::policy::Policy::default(),
            },
        );
        assert_eq!(
            record["shared_paths"][0]["path"],
            shared.to_string_lossy().as_ref()
        );
        let sbpl = provenant_confinement::permissions::snapshot::render(
            plan.permissions(),
            &profile,
            &home,
        )?;
        let lock_dir = provenant_os::fs::Directory::open_anchor(&shared)?;
        let release = lock_dir.try_lock(
            std::ffi::OsStr::new("release.lock"),
            provenant_os::fs::LockMode::Exclusive,
        )?;
        let lock = shared.join("lane.lock");
        let ready = shared.join("ready");
        let started = shared.join("host-started");
        let acquired = shared.join("host-acquired");
        let release_path = shared.join("release.lock");
        std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let lane = scope.spawn(|| {
                let argv = [OsString::from("/usr/bin/sandbox-exec"), "-p".into(), sbpl.into(), "/usr/bin/perl".into(), "-e".into(),
                    "open(my $f, '>>', $ARGV[0]) or die $!; flock($f, 2) or die $!; open(my $r, '>', $ARGV[1]) or die $!; close($r); open(my $g, '>>', $ARGV[2]) or die $!; flock($g, 2) or die $!;".into(),
                    lock.as_os_str().to_owned(), ready.as_os_str().to_owned(), release_path.as_os_str().to_owned()];
                let mut options = ExecOptions::new(&argv, Path::new("/"), Duration::from_secs(20));
                options.stderr = StreamPolicy::Capture { limit: 1024 };
                executor.execute(options)
            });
            provenant_test_support::wait_for(
                "lane lock",
                Duration::from_secs(10),
                || ready.exists(),
                |ready| *ready,
            )?;
            assert!(
                lock_dir
                    .try_lock(
                        std::ffi::OsStr::new("lane.lock"),
                        provenant_os::fs::LockMode::Exclusive
                    )
                    .is_err()
            );
            let host = scope.spawn(|| {
                let argv = [OsString::from("/usr/bin/perl"), "-e".into(),
                    "open(my $f, '>>', $ARGV[0]) or die $!; open(my $s, '>', $ARGV[1]) or die $!; close($s); flock($f, 2) or die $!; open(my $a, '>', $ARGV[2]) or die $!;".into(),
                    lock.as_os_str().to_owned(), started.as_os_str().to_owned(), acquired.as_os_str().to_owned()];
                let mut options = ExecOptions::new(&argv, Path::new("/"), Duration::from_secs(20));
                options.stderr = StreamPolicy::Capture { limit: 1024 };
                executor.execute(options)
            });
            provenant_test_support::wait_for(
                "host contender",
                Duration::from_secs(10),
                || started.exists(),
                |started| *started,
            )?;
            assert!(!acquired.exists());
            drop(release);
            let lane = lane.join().map_err(|_| "lane thread")??;
            let host = host.join().map_err(|_| "host thread")??;
            assert_eq!(lane.termination, Termination::Exit(0), "{lane:?}");
            assert_eq!(host.termination, Termination::Exit(0), "{host:?}");
            assert!(acquired.exists());
            Ok(())
        })?;
        Ok(())
    }
}
