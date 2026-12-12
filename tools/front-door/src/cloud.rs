//! Command edge for `provenant cloud`: one provider submission and one result
//! fetch. No polling, retry or supervision; the provider owns the session.
use crate::{emit, fail, fail_with_diagnostic, roots};
use provenant_cli::Globals;
use provenant_cli::cloud::{self, Cloud, LaunchRecord, Provider};
use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination};
use provenant_records::{CommandResult, Outcome};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

type Error = Box<dyn std::error::Error>;

pub fn run(command: Cloud, globals: &Globals) -> u8 {
    let leaf = match &command {
        Cloud::Launch(_) => "cloud launch",
        Cloud::Collect(_) => "cloud collect",
    };
    let result = roots::selected_project(globals.project.as_deref(), true)
        .map_err(Error::from)
        .and_then(|project| match command {
            Cloud::Launch(launch) => {
                let result = launch_session(&project, &launch)?;
                let capture = || -> Result<(), Error> {
                    let resolved = roots::resolve(
                        globals,
                        roots::Workspace::Checkout,
                        roots::Product::Required,
                    )?;
                    use provenant_records::custody::{Subject, SubjectKind};
                    let key = result.0["key"].as_str().ok_or("cloud key missing")?;
                    let branch = result.0["record"]["branch"]
                        .as_str()
                        .ok_or("cloud branch missing")?;
                    crate::custody::acquire(
                        &resolved,
                        &[
                            Subject::new(SubjectKind::CloudKey, key),
                            Subject::new(SubjectKind::Branch, branch),
                        ],
                    )
                };
                if let Err(error) = capture() {
                    provenant_fabric_runtime::custody::warning(format_args!(
                        "cloud custody pending: {error}"
                    ));
                }
                Ok(result)
            }
            Cloud::Collect(collect) => {
                let resolved = roots::resolve(
                    globals,
                    roots::Workspace::Checkout,
                    roots::Product::Required,
                )?;
                let layout = roots::project_layout(&resolved.roots, &project)?;
                // The one forge remote for this command, resolved by the owner
                // and passed down; no consumer rediscovers it.
                // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
                let state = resolved.roots.state.as_path();
                let ports = provenant_config::PortTable::read_for(Some(project.as_path()), state)?;
                let policy = provenant_config::operation_policy(state, &project, &ports);
                let config = provenant_config::ForgeConfig::new(&ports, (*policy).clone());
                let git = provenant_config::ForgeGit::new(&project)?;
                let remote = provenant_config::ForgeContext::remote(&config, &git)?.value;
                let result = collect_result(&project, &layout, state, &collect, &remote)?;
                let capture = || -> Result<(), Error> {
                    let resolved = roots::resolve(
                        globals,
                        roots::Workspace::Checkout,
                        roots::Product::Required,
                    )?;
                    crate::custody::collect_cloud(
                        &resolved,
                        result.0["key"].as_str().ok_or("cloud key missing")?,
                        result.0["branch"].as_str().ok_or("cloud branch missing")?,
                        result.0["worktree"]
                            .as_str()
                            .ok_or("cloud worktree missing")?,
                    )
                };
                if let Err(error) = capture() {
                    provenant_fabric_runtime::custody::warning(format_args!(
                        "cloud collection custody pending: {error}"
                    ));
                }
                Ok(result)
            }
        });
    match result {
        Ok((data, human)) => emit(
            &CommandResult::new(leaf, Outcome::Ok, data),
            globals,
            &human,
            false,
        ),
        Err(error) => {
            let code = if leaf == "cloud launch" {
                "CLOUD_LAUNCH"
            } else {
                "CLOUD_COLLECT"
            };
            if let Some(diagnostic) = project_binding_directory_diagnostic(error.as_ref()) {
                fail_with_diagnostic(leaf, Outcome::Invalid, code, &diagnostic, globals)
            } else {
                fail(
                    leaf,
                    Outcome::Error,
                    code,
                    &error.to_string(),
                    provenant_records::command_result::NextStep::condition(
                        "check the reported cloud error and connection, then rerun the cloud command",
                    ),
                    globals,
                )
            }
        }
    }
}

fn project_binding_directory_diagnostic(
    error: &(dyn std::error::Error + 'static),
) -> Option<provenant_records::diagnostic::Diagnostic> {
    let error = error.downcast_ref::<provenant_config::ConfigError>()?;
    provenant_fabric_runtime::coordination::facade::FacadeError::project_binding_directory_diagnostic(
        error,
        provenant_records::diagnostic::Destination::Local,
    )
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn exec(
    argv: &[OsString],
    cwd: &Path,
    stdin: Option<&[u8]>,
    seconds: u64,
) -> Result<Output, Error> {
    let mut options = ExecOptions::new(argv, cwd, Duration::from_secs(seconds));
    options.stdin = stdin;
    options.process_group = true;
    options.stdout = StreamPolicy::Capture {
        limit: 8 * 1024 * 1024,
    };
    options.stderr = StreamPolicy::Capture { limit: 256 * 1024 };
    let outcome = SystemExecutor::new(1)?.execute(options)?;
    Ok(Output {
        ok: outcome.termination == Termination::Exit(0) && !outcome.timed_out,
        stdout: String::from_utf8_lossy(&outcome.stdout.bytes).into_owned(),
        stderr: String::from_utf8_lossy(&outcome.stderr.bytes).into_owned(),
    })
}

fn git(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<String, Error> {
    let argv: Vec<OsString> = std::iter::once("git")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    let output = exec(&argv, cwd, stdin, 300)?;
    if !output.ok {
        return Err(format!("git {} failed: {}", args.join(" "), excerpt(&output.stderr)).into());
    }
    Ok(output.stdout.trim().to_owned())
}

fn excerpt(text: &str) -> String {
    provenant_core::bounded_line(text.trim(), 600)
}

/// Launch records live with the repository's Git data, not the state root.
fn record_path(project: &Path, key: &str) -> Result<PathBuf, Error> {
    let common = git(
        project,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        None,
    )?;
    Ok(PathBuf::from(common).join(format!("provenant/cloud/{key}.json")))
}

fn nonce() -> Result<String, Error> {
    let mut bytes = [0_u8; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(provenant_core::hex(&bytes))
}

fn launch_session(project: &Path, launch: &cloud::Launch) -> Result<(Value, String), Error> {
    let brief = std::fs::read_to_string(&launch.file)?;
    let head = git(project, &["rev-parse", "HEAD"], None)?;
    let base = match &launch.base {
        Some(base) => base.clone(),
        None => match git(project, &["rev-parse", "--abbrev-ref", "HEAD"], None)? {
            branch if branch != "HEAD" => branch,
            _ => return Err("HEAD is detached; pass --base BRANCH".into()),
        },
    };
    let mut human = String::new();
    // Warn rather than refuse: the base may be pushed by another route.
    if git(project, &["branch", "-r", "--contains", &head], None)?.is_empty() {
        human.push_str(
            "warning: HEAD is on no remote branch; push it so the session can start from it\n",
        );
    }
    let nonce = nonce()?;
    let mut record = LaunchRecord {
        provider: launch.provider,
        id: String::new(),
        url: None,
        branch: launch
            .branch
            .clone()
            .unwrap_or_else(|| format!("cloud/{nonce}")),
        base,
        head,
        nonce,
    };
    let prompt = cloud::handoff_brief(&brief, &record);
    let (argv, stdin) = cloud::launch_argv(launch, &record, &prompt)?;
    let argv = match launch.provider {
        Provider::Claude => cloud::pty_wrap(argv, cfg!(target_os = "macos")),
        Provider::Codex => argv,
    };
    let output = exec(&argv, project, stdin.as_deref(), 300)?;
    let printed = format!("{}\n{}", output.stdout, output.stderr);
    let session = cloud::parse_session(&printed);
    let Some((id, url)) = session.filter(|_| output.ok) else {
        return Err(format!(
            "the provider did not start a session: {}",
            excerpt(&printed)
        )
        .into());
    };
    record.id = id;
    record.url = url;
    let key = cloud::record_key(&record.id);
    if key.is_empty() {
        return Err("the provider printed an unusable session identity".into());
    }
    let path = record_path(project, &key)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&record)?)?;
    let collect = format!("provenant cloud collect {key}");
    human.push_str(&format!(
        "session {}\nlink {}\nbranch {}\ncollect with `{collect}`\n",
        record.id,
        record.url.as_deref().unwrap_or("unknown"),
        record.branch,
    ));
    Ok((
        json!({"key": key, "record": record, "record_path": path.display().to_string(), "collect": collect}),
        human,
    ))
}

fn collect_result(
    project: &Path,
    layout: &provenant_confinement::worktrees::ProjectLayout,
    host_state: &Path,
    collect: &cloud::Collect,
    forge_remote: &str,
) -> Result<(Value, String), Error> {
    let key = cloud::record_key(&collect.id);
    let path = record_path(project, &key)?;
    let record: LaunchRecord = serde_json::from_slice(
        &std::fs::read(&path).map_err(|_| format!("no launch record for `{key}`"))?,
    )?;
    let link = record
        .url
        .as_deref()
        .unwrap_or("the provider's session list");
    let branch = collect
        .branch
        .clone()
        .unwrap_or_else(|| record.branch.clone());
    let worktree = cloud::collect_path(
        layout.project(),
        host_state,
        layout.root(),
        collect.path.as_deref(),
        &branch,
    )?;
    let target = worktree.display().to_string();
    match record.provider {
        Provider::Claude => {
            let (remote, oid) = find_branch(project, &branch, &record.nonce, forge_remote)?
                .ok_or_else(|| {
                    format!("no pushed branch found for this session yet; open {link}")
                })?;
            git(
                project,
                &[
                    "-c",
                    "fetch.fsckObjects=true",
                    "fetch",
                    "--no-tags",
                    forge_remote,
                    &remote,
                ],
                None,
            )?;
            git(
                project,
                &["worktree", "add", &target, "-b", &branch, &oid],
                None,
            )?;
            Ok((
                json!({"key": key, "worktree": target, "branch": branch, "remote": remote, "head": oid}),
                format!("{target} on {branch} at {oid} (from {remote})\n"),
            ))
        }
        Provider::Codex => {
            let argv = ["codex", "cloud", "diff", record.id.as_str()].map(OsString::from);
            let output = exec(&argv, project, Some(&[]), 300)?;
            if !output.ok || output.stdout.trim().is_empty() {
                return Err(format!(
                    "no diff for this session yet; open {link}: {}",
                    excerpt(&output.stderr)
                )
                .into());
            }
            git(
                project,
                &["worktree", "add", &target, "-b", &branch, &record.head],
                None,
            )?;
            git(
                &worktree,
                &["apply", "--index"],
                Some(output.stdout.as_bytes()),
            )?;
            Ok((
                json!({"key": key, "worktree": target, "branch": branch, "head": record.head, "applied": true}),
                format!("{target} on {branch}: session diff applied and staged, not committed\n"),
            ))
        }
    }
}

/// The named branch on the forge remote, else a `claude/*` branch whose head
/// carries this launch's trailer. Returns the remote ref and its head.
fn find_branch(
    project: &Path,
    branch: &str,
    nonce: &str,
    forge_remote: &str,
) -> Result<Option<(String, String)>, Error> {
    let named = format!("refs/heads/{branch}");
    let listed = git(
        project,
        &["ls-remote", forge_remote, &named, "refs/heads/claude/*"],
        None,
    )?;
    let refs: Vec<(String, String)> = listed
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(oid, name)| (name.to_owned(), oid.to_owned()))
        .collect();
    if let Some(found) = refs.iter().find(|(name, _)| *name == named) {
        return Ok(Some(found.clone()));
    }
    let trailer = cloud::trailer(nonce);
    for (name, oid) in refs.into_iter().take(64) {
        git(
            project,
            &[
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--no-tags",
                forge_remote,
                &name,
            ],
            None,
        )?;
        if git(project, &["log", "-1", "--format=%B", &oid], None)?
            .lines()
            .any(|line| line.trim() == trailer)
        {
            return Ok(Some((name, oid)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod diagnostic_tests {
    #[test]
    // Spec: docs/specs/routing.md#provider-configuration-and-local-diagnostics
    fn excerpt_bounds_local_diagnostics_without_scanning_task_text() {
        assert_eq!(
            super::excerpt("  pass: fix the code\npassword=fixture-token  "),
            "pass: fix the code password=fixture-token"
        );
        assert!(super::excerpt(&"é".repeat(1000)).chars().count() <= 600);
    }

    #[test]
    fn unsafe_binding_error_keeps_safe_local_location_and_remedy() {
        let error = provenant_config::ConfigError::ProjectBindingDirectoryUnsafe {
            path: std::path::PathBuf::from("/private/project-state"),
            mode: 0o755,
            owner_matches: true,
        };
        let diagnostic = super::project_binding_directory_diagnostic(&error).unwrap();
        assert!(diagnostic.detail.as_deref().is_some_and(|detail| {
            detail.contains("/private/project-state") && detail.contains("mode 0755")
        }));
        assert!(
            diagnostic
                .next
                .as_deref()
                .is_some_and(|next| { next.contains("chmod 700 '/private/project-state'") })
        );
        assert!(
            super::project_binding_directory_diagnostic(
                &provenant_config::ConfigError::InvalidProjectBinding
            )
            .is_none()
        );
    }
}

#[cfg(test)]
mod forge_remote_tests {
    /// Cloud fetch and `ls-remote` follow the declared remote, not `origin`.
    /// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    #[test]
    fn collect_uses_the_declared_remote_for_ls_remote_and_trailer_fetch()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        let project = temp.path().join("project");
        let bare = temp.path().join("upstream.git");
        std::fs::create_dir_all(&project)?;
        provenant_os::fixture::private_state_dir(&state)?;
        let git = |dir: &std::path::Path, args: &[&str]| {
            provenant_os::fixture::run_git(dir, args).map(|_| ())
        };
        git(
            temp.path(),
            &["init", "--bare", bare.to_str().expect("path")],
        )?;
        git(&project, &["init", "-q"])?;
        std::fs::write(project.join("fixture.txt"), "fixture\n")?;
        git(&project, &["add", "."])?;
        let nonce = "session-nonce";
        let trailer = super::cloud::trailer(nonce);
        git(
            &project,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "initial",
            ],
        )?;
        git(
            &project,
            &["remote", "add", "upstream", bare.to_str().expect("path")],
        )?;
        git(
            &project,
            &["push", "-q", "upstream", "HEAD:refs/heads/trunk"],
        )?;
        let publisher = temp.path().join("publisher");
        std::fs::create_dir_all(&publisher)?;
        git(&publisher, &["init", "-q", "-b", "session"])?;
        std::fs::write(publisher.join("fixture.txt"), "remote session\n")?;
        git(&publisher, &["add", "."])?;
        git(
            &publisher,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "cloud session",
                "-m",
                &trailer,
            ],
        )?;
        git(
            &publisher,
            &["remote", "add", "upstream", bare.to_str().expect("path")],
        )?;
        git(
            &publisher,
            &["push", "-q", "upstream", "HEAD:refs/heads/claude/session"],
        )?;
        std::fs::create_dir_all(project.join(".provenant"))?;
        std::fs::write(
            project.join(".provenant/ports.json"),
            r#"{"git":{"remote":"upstream"}}"#,
        )?;

        let ports = provenant_config::PortTable::read_for(Some(&project), &state)?;
        let policy = provenant_config::operation_policy(&state, &project, &ports);
        let config = provenant_config::ForgeConfig::new(&ports, (*policy).clone());
        let metadata = provenant_config::ForgeGit::new(&project)?;
        let remote = provenant_config::ForgeContext::remote(&config, &metadata)?.value;
        assert_eq!(remote, "upstream");

        let published = provenant_os::fixture::run_git(
            &project,
            &["ls-remote", &remote, "refs/heads/claude/session"],
        )?;
        let oid = String::from_utf8_lossy(&published)
            .split_once('\t')
            .ok_or("remote trailer ref missing")?
            .0
            .to_owned();
        assert!(
            provenant_os::fixture::run_git(&project, &["cat-file", "-e", &oid]).is_err(),
            "the publisher commit must not already exist in the collecting checkout"
        );
        let found = super::find_branch(&project, "missing", nonce, &remote)?
            .expect("the declared remote's trailer branch is found after fetch");
        assert_eq!(found.0, "refs/heads/claude/session");
        assert_eq!(found.1, oid);
        provenant_os::fixture::run_git(&project, &["cat-file", "-e", &found.1])?;
        Ok(())
    }
}
