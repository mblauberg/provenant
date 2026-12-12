//! Host Git conformance with a linked worktree and a local bare remote.
use super::delivery::*;
use super::*;
use provenant_core::{CancelToken, Clock, GitOid, ProjectId};
use provenant_os::exec::{ExecOptions, Executor, SystemExecutor, Termination};
use provenant_os::fs::Directory;
use std::{ffi::OsString, path::Path, time::Duration};

#[derive(Default)]
struct TerminalFixtureOptions {
    resume_after_publish: bool,
    advance_after_publish: bool,
    budget_stop: bool,
    // Publish a host merge, then crash before the worktree advance so the
    // resumed settlement must recognise its own merge.
    merge_after_publish: bool,
    stage_deletion: Option<&'static str>,
    // Crash after a fast-forward, then move the branch to a foreign two-parent
    // merge of the verified head. `Some(true)` puts the head first.
    foreign_merge_after_publish: Option<bool>,
}

pub(super) struct PrepareFixture {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    pub(super) environment: Vec<(OsString, OsString)>,
    pub(super) writer: WriterRequest,
    pub(super) request: WriterDeliveryRequest,
}

pub(super) fn registered_writer_project_id(
    project: &Path,
    home: &Path,
    checkout: &Path,
    state: &Path,
) -> std::result::Result<ProjectId, Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(home)?;
    std::fs::create_dir_all(checkout)?;
    let mut inputs = provenant_core::RootInputs::new(home.to_path_buf(), checkout.to_path_buf());
    inputs.state_dir = Some(state.to_path_buf());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    std::fs::create_dir_all(roots.state.as_path())?;
    std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(
        roots.state.as_path(),
        std::fs::Permissions::from_mode(0o700),
    )?;
    struct Free;
    impl provenant_confinement::worktrees::WorkerObserver for Free {
        fn observe_roots(
            &self,
            roots: &[std::path::PathBuf],
        ) -> std::collections::BTreeMap<
            std::path::PathBuf,
            provenant_confinement::worktrees::Occupancy,
        > {
            roots
                .iter()
                .cloned()
                .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
                .collect()
        }
    }
    let clock = provenant_os::clock::SystemClock;
    let cancel = CancelToken::new();
    let workers = Free;
    Ok(
        provenant_confinement::worktrees::with_context_using_workers(
            &roots,
            home,
            project,
            &clock,
            &cancel,
            &workers,
            |context| Ok(context.binding.project_id()),
        )?,
    )
}

// Medium: real filesystem locking with the remote process edge supplied as a callback.

// Medium: a real contended fetch lock with an exhausted wait budget.

// Medium: an external Git client holds a real tracking-ref lock.

/// A project with a bare `origin` whose branches the test writes as packed
/// refs, so a case-insensitive host can still hold both spellings.
struct OriginFixture {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    project: std::path::PathBuf,
    home: std::path::PathBuf,
    remote: std::path::PathBuf,
    git: std::path::PathBuf,
}

impl OriginFixture {
    fn run_in(
        &self,
        directory: &Path,
        args: &[&str],
    ) -> std::result::Result<String, Box<dyn std::error::Error>> {
        let output = provenant_os::fixture::git_command_at(&self.git)
            .env_clear()
            .envs(provenant_os::fixture::fixture_git_settings())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_DIR", directory)
            .env("GIT_WORK_TREE", &self.project)
            .current_dir(&self.project)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn local(&self, args: &[&str]) -> std::result::Result<String, Box<dyn std::error::Error>> {
        self.run_in(&self.project.join(".git"), args)
    }

    fn new() -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let fixture = Self {
            project: root.join("project"),
            home: root.join("home"),
            remote: root.join("remote.git"),
            git: provenant_os::git::git_executable().ok_or("git unavailable")?,
            root,
            _temp: temp,
        };
        std::fs::create_dir(&fixture.project)?;
        std::fs::create_dir(&fixture.home)?;
        fixture.local(&["init", "-q"])?;
        fixture.commit("initial")?;
        fixture.run_in(&fixture.remote, &["init", "-q"])?;
        fixture.run_in(&fixture.remote, &["config", "--local", "core.bare", "true"])?;
        let remote = fixture.remote.to_str().ok_or("remote path")?;
        fixture.local(&["remote", "add", "origin", remote])?;
        fixture.local(&["push", "-q", "origin", "HEAD:refs/heads/main"])?;
        fixture.local(&["fetch", "-q", "origin"])?;
        fixture.local(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ])?;
        Ok(fixture)
    }

    fn commit(&self, message: &str) -> std::result::Result<String, Box<dyn std::error::Error>> {
        self.local(&["commit", "--allow-empty", "-qm", message])?;
        self.local(&["rev-parse", "HEAD"])
    }

    /// Advertise exactly these branches, with `default` as the remote HEAD.
    fn advertise(
        &self,
        branches: &[(&str, &str)],
        default: &str,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _ = self.run_in(&self.remote, &["update-ref", "-d", "refs/heads/main"]);
        // The header promises byte order, which Git relies on for lookups.
        let mut branches = branches.to_vec();
        branches.sort_by_key(|(name, _)| name.as_bytes().to_vec());
        let mut packed = String::from("# pack-refs with: sorted\n");
        for (name, oid) in branches {
            packed.push_str(&format!("{oid} refs/heads/{name}\n"));
        }
        std::fs::write(self.remote.join("packed-refs"), packed)?;
        self.run_in(
            &self.remote,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        )?;
        Ok(())
    }

    fn refresh(&self, git: Option<&Path>) -> crate::Result<()> {
        let mut environment: Vec<(OsString, OsString)> = vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), self.home.as_os_str().to_owned()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ];
        if let Some(git) = git {
            environment.push(("PROVENANT_GIT".into(), git.as_os_str().to_owned()));
        }
        let custody_project = registered_writer_project_id(
            &self.project,
            &self.home,
            &self.root.join("checkout"),
            &self.root.join("state"),
        )
        .map_err(|error| crate::RunError::Io(std::io::Error::other(error.to_string())))?;
        let writer = WriterRequest {
            extra: Default::default(),
            custody_project: Some(custody_project),
            project: self.project.clone(),
            worktree: self.project.clone(),
        };
        HostDeliveryContext::new(environment).refresh_origin_with(
            &writer,
            &self.project.join(".git"),
            "origin",
        )?;
        Ok(())
    }
}

impl PrepareFixture {
    pub(super) fn new() -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let project = root.join("project");
        let home = root.join("home");
        std::fs::create_dir(&project)?;
        std::fs::create_dir(&home)?;
        let mut fixture = Self {
            _temp: temp,
            root: root.clone(),
            environment: vec![
                ("HOME".into(), home.into_os_string()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ]
            .into_iter()
            .chain(provenant_os::fixture::fixture_git_settings())
            .collect(),
            writer: WriterRequest {
                extra: Default::default(),
                custody_project: None,
                project,
                worktree: root.join("lane"),
            },
            request: WriterDeliveryRequest {
                extra: Default::default(),
                mode: Default::default(),
                remote: provenant_records::run::Destination::from_name("origin")
                    .expect("fixture remote"),
                branch: "published/lane".into(),
                open_pr: false,
                fast_forward_only: false,
            },
        };
        fixture.git(&["init", "-q"])?;
        fixture.git(&["commit", "--allow-empty", "-qm", "Initial"])?;
        let remote = root.join("remote.git");
        fixture.git(&["init", "--bare", "-q", remote.to_str().ok_or("remote")?])?;
        fixture.git(&["remote", "add", "origin", remote.to_str().ok_or("remote")?])?;
        fixture.git(&[
            "worktree",
            "add",
            "-qb",
            "lane",
            fixture.writer.worktree.to_str().ok_or("lane")?,
        ])?;
        let custody_project = registered_writer_project_id(
            &fixture.writer.project,
            &root.join("home"),
            &root.join("checkout"),
            &root.join("state"),
        )?;
        fixture.writer.custody_project = Some(custody_project);
        Ok(fixture)
    }
    pub(super) fn git(&self, args: &[&str]) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let git = provenant_os::git::git_executable().ok_or("git executable")?;
        let argv: Vec<OsString> = std::iter::once(git.into_os_string())
            .chain(args.iter().map(OsString::from))
            .collect();
        let mut options = ExecOptions::new(&argv, &self.writer.project, Duration::from_secs(5));
        options.env = Some(&self.environment);
        let output = SystemExecutor::new(1)?.execute(options)?;
        assert_eq!(
            output.termination,
            Termination::Exit(0),
            "{}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
        Ok(())
    }
    fn executable(&self, path: &Path, script: &str) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    fn prepare(&self) -> Result<HostDeliveryContext> {
        self.prepare_with_forge(&crate::forge_for("origin", "", &[]))
    }
    /// Prepare with the owner's resolved forge context, as a launched command
    /// does. Tests that assert protection must pass the context they resolved
    /// rather than rely on a second discovery.
    /// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    fn prepare_with_forge(
        &self,
        forge: &provenant_config::ForgeContext,
    ) -> Result<HostDeliveryContext> {
        // Production passes the state root explicitly, so a broken captured
        // HOME is reported by its own environment check.
        HostDeliveryContext::new(self.environment.clone())
            .with_lane_access(
                Some(provenant_records::LaneAccessReceipt {
                    access: provenant_records::LaneAccess::Isolated,
                    source: provenant_records::Layer::Launch,
                    key: "lanes.access".into(),
                    extra: Default::default(),
                }),
                Some(true),
            )
            .with_host_state(&self.root.join("state"))
            .with_forge(forge)
            .prepare(&self.writer, &self.request)
    }
    /// The production layout for the fixture's terminal attempt: its record
    /// under `state/attempts/<id>` and its scratch under
    /// `state/attempt-scratch/<id>/tmp` (#3947).
    pub(crate) fn attempt_layout(
        &self,
    ) -> std::io::Result<(std::path::PathBuf, std::path::PathBuf)> {
        crate::tests::scratch_layout(&self.root.join("state"), crate::tests::exit().scope.attempt)
    }

    pub(crate) fn lane_git(
        &self,
        args: &[&str],
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut command = vec!["-C", self.writer.worktree.to_str().ok_or("lane")?];
        command.extend_from_slice(args);
        self.git(&command)
    }
    /// Run Git in the primary checkout and return its trimmed stdout.
    pub(crate) fn git_text(
        &self,
        args: &[&str],
    ) -> std::result::Result<String, Box<dyn std::error::Error>> {
        let git = provenant_os::git::git_executable().ok_or("git executable")?;
        let output = provenant_os::fixture::git_command_at(&git)
            .env_clear()
            .envs(self.environment.iter().map(|(key, value)| (key, value)))
            .current_dir(&self.writer.project)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(
                format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }
    pub(crate) fn commit(
        &self,
        path: &Path,
        message: &str,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        self.git(&[
            "-C",
            path.to_str().ok_or("commit path")?,
            "commit",
            "--allow-empty",
            "-qm",
            message,
        ])
    }
    fn terminal(
        &self,
        write: impl FnOnce() -> std::result::Result<(), Box<dyn std::error::Error>>,
    ) -> std::result::Result<bool, Box<dyn std::error::Error>> {
        self.terminal_via("origin", None, write)
    }
    fn terminal_via(
        &self,
        remote: &str,
        base_ref: Option<&str>,
        write: impl FnOnce() -> std::result::Result<(), Box<dyn std::error::Error>>,
    ) -> std::result::Result<bool, Box<dyn std::error::Error>> {
        self.terminal_via_inner(remote, base_ref, false, false, false, write)
    }
    fn terminal_via_merged_resume(
        &self,
        stage_deletion: Option<&'static str>,
        write: impl FnOnce() -> std::result::Result<(), Box<dyn std::error::Error>>,
    ) -> std::result::Result<bool, Box<dyn std::error::Error>> {
        self.terminal_via_with(
            "origin",
            None,
            TerminalFixtureOptions {
                resume_after_publish: true,
                merge_after_publish: true,
                stage_deletion,
                ..TerminalFixtureOptions::default()
            },
            None,
            || {
                write()?;
                Ok(())
            },
        )
    }
    fn terminal_via_foreign_merge_resume(
        &self,
        head_first: bool,
        write: impl FnOnce() -> std::result::Result<(), Box<dyn std::error::Error>>,
    ) -> std::result::Result<bool, Box<dyn std::error::Error>> {
        self.terminal_via_with(
            "origin",
            None,
            TerminalFixtureOptions {
                resume_after_publish: true,
                foreign_merge_after_publish: Some(head_first),
                ..TerminalFixtureOptions::default()
            },
            None,
            write,
        )
    }
    fn terminal_via_inner(
        &self,
        remote: &str,
        base_ref: Option<&str>,
        resume_after_publish: bool,
        advance_after_publish: bool,
        budget_stop: bool,
        write: impl FnOnce() -> std::result::Result<(), Box<dyn std::error::Error>>,
    ) -> std::result::Result<bool, Box<dyn std::error::Error>> {
        self.terminal_via_with(
            remote,
            base_ref,
            TerminalFixtureOptions {
                resume_after_publish,
                advance_after_publish,
                budget_stop,
                merge_after_publish: false,
                stage_deletion: None,
                foreign_merge_after_publish: None,
            },
            None,
            || {
                write()?;
                Ok(())
            },
        )
    }
    fn terminal_via_with(
        &self,
        _remote: &str,
        base_ref: Option<&str>,
        options: TerminalFixtureOptions,
        work: Option<crate::writer::StopWorkPolicy<'_>>,
        write: impl FnOnce() -> std::result::Result<(), Box<dyn std::error::Error>>,
    ) -> std::result::Result<bool, Box<dyn std::error::Error>> {
        let TerminalFixtureOptions {
            resume_after_publish,
            advance_after_publish,
            budget_stop,
            merge_after_publish,
            stage_deletion,
            foreign_merge_after_publish,
        } = options;
        use provenant_confinement::{GitRead, UtilityBudget, UtilityRuntime};
        use provenant_core::{CancelToken, Clock, WaitBudget};
        use provenant_os::fs::Directory;
        use provenant_supervisor::custody::{RecoveryState, WriterBinding};
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;

        let state = self.root.join("state");
        let (attempt_path, temporary) = self.attempt_layout()?;
        // A lane fixture may already have built the attempt and its scratch tree.
        for path in [&state, &attempt_path] {
            provenant_os::fixture::private_state_dir(path)?;
        }
        std::fs::set_permissions(
            self.root.join("home"),
            std::fs::Permissions::from_mode(0o700),
        )?;
        let attempt = Directory::open_anchor(&attempt_path)?;
        let utility = UtilityRuntime::new(
            provenant_os::git::git_executable().ok_or("git executable")?,
            self.root.join("home"),
            &state,
        )?;
        let executor = SystemExecutor::new(1)?;
        let cancel = CancelToken::new();
        let budget = UtilityBudget::bounded(Duration::from_secs(5))?;
        let repo = utility.open_repo(&executor, &self.writer.project, budget, &cancel)?;
        let worktree = provenant_confinement::verify_worktree(&repo, &self.writer.worktree)?;
        let head = provenant_confinement::run_utility(
            &executor,
            GitRead::RevParseHead,
            worktree.repo(),
            &utility,
            budget,
            &cancel,
        )?;
        assert_eq!(head.termination, Termination::Exit(0));
        let base = GitOid::parse(std::str::from_utf8(&head.stdout.bytes)?.trim())?;
        let layout =
            utility.project_layout_for_common(&executor, repo.common_git_dir(), budget, &cancel)?;
        let executor_root = repo.root_path().to_path_buf();
        let executor_root_identity = repo.root_identity();
        let launch = writer::WriterLaunch {
            worktree,
            branch: provenant_confinement::repo::GitRefName::new("refs/heads/lane")?,
            layout,
            executor_root,
            executor_root_identity,
            base,
            custody: None,
            facts: Default::default(),
        };
        let scope = provenant_records::custody::Scope {
            generation: 1,
            ..tests::exit().scope
        };
        launch.snapshot(
            &state,
            &attempt,
            scope,
            &provenant_records::policy::Policy::default(),
        )?;
        let binding = WriterBinding::from_verified(
            launch.worktree.repo().root_dir(),
            launch.worktree.repo().private_dir(),
            launch.branch.as_str(),
            base,
        )?;
        let clock = provenant_core::TestClock::new(
            provenant_core::WallTime::from_micros(0)?,
            provenant_core::MonoTime::from_micros(0),
        );
        let mut recovery = provenant_supervisor::fixture::acquire_writer_with_binding(
            Directory::open_anchor(&state)?,
            scope,
            binding,
            WaitBudget::cli(clock.mono_now(), 1)?,
            &cancel,
            &clock,
        )?
        .into_recovery()?;
        assert_eq!(recovery.observe(), RecoveryState::Absent);
        write()?;
        let scratch = temporary.join("candidate-0");
        std::fs::create_dir_all(&scratch)?;
        let git_executable = provenant_os::git::git_executable().ok_or("git executable")?;
        let tip = crate::objects::resolve_ref(
            &git_executable,
            launch.worktree.repo(),
            launch.branch.as_str(),
        )?;
        if crate::objects::bound_source(&attempt)?.is_none() {
            crate::objects::prepare_bound(
                &git_executable,
                launch.worktree.repo(),
                &attempt,
                &scratch,
                launch.branch.as_str(),
                base,
            )?;
            std::fs::write(
                scratch.join("git-common/refs/heads/lane"),
                format!("{tip}\n"),
            )?;
        }
        // Publication reads the sealed request for its launch base ref; the
        // delivery destination is one of the refs a host operation may not move.
        let mut request = tests::input().request;
        request.task.base_ref = base_ref.map(str::to_owned);
        request.task.deliver = Some(self.request.clone());
        crate::artifacts::seal(
            &attempt,
            "request.json",
            &crate::db::bytes(&request)?,
            RECORD_LIMIT,
        )?;
        recovery.prepare_settlement()?;
        let mut settlement =
            crate::settlement::Guard::claim(&attempt, scope, &clock)?.ok_or("settlement owner")?;
        if resume_after_publish {
            let source = crate::objects::bound_source(&attempt)?.ok_or("private Git source")?;
            let tip = crate::objects::private_tip(&source, launch.branch.as_str())?;
            settlement.set_head(tip)?;
            settlement.set_base(base)?;
            crate::objects::settle(
                &git_executable,
                launch.worktree.repo(),
                Some(&source.objects),
                tip,
            )?;
            settlement.advance(crate::settlement::Phase::Publish)?;
            let capture =
                |args: &[&str]| -> std::result::Result<String, Box<dyn std::error::Error>> {
                    let outcome = provenant_os::fixture::git_command_at(&git_executable)
                        .env_clear()
                        .envs(self.environment.iter().map(|(key, value)| (key, value)))
                        .current_dir(&self.writer.project)
                        .args(args)
                        .output()?;
                    assert!(
                        outcome.status.success(),
                        "{}",
                        String::from_utf8_lossy(&outcome.stderr)
                    );
                    Ok(String::from_utf8(outcome.stdout)?.trim().to_owned())
                };
            if merge_after_publish {
                // The host commits from the launch base without entering the
                // lane's private Git. Its native index holds the host commit.
                self.git(&["update-ref", launch.branch.as_str(), &base.to_string()])?;
                self.lane_git(&["read-tree", &base.to_string()])?;
                std::fs::write(self.writer.worktree.join("host.txt"), "host work\n")?;
                self.lane_git(&["add", "host.txt"])?;
                self.commit(&self.writer.worktree, "host diverged")?;
            }
            if let Some(head_first) = foreign_merge_after_publish {
                // A manual merge someone else made from the verified head: the
                // old parent-shape gate could not tell it from the lane's own.
                // Its tree predates the head's worktree file, so a wrongly
                // accepted tip would remove that file on resume.
                let tree = capture(&["rev-parse", &format!("{base}^{{tree}}")])?;
                let other = capture(&[
                    "commit-tree",
                    &tree,
                    "-p",
                    &base.to_string(),
                    "-m",
                    "sibling history",
                ])?;
                let parents = if head_first {
                    [tip.to_string(), other]
                } else {
                    [other, tip.to_string()]
                };
                let foreign = capture(&[
                    "commit-tree",
                    &tree,
                    "-p",
                    &parents[0],
                    "-p",
                    &parents[1],
                    "-m",
                    "foreign merge of the verified head",
                ])?;
                self.git(&["update-ref", launch.branch.as_str(), &foreign])?;
            }
            if merge_after_publish || foreign_merge_after_publish.is_some() {
                // A crash before the phase checkpoint leaves the attempt's
                // extra pins behind, just as a real interrupted settlement would.
                let extra_pin = format!("refs/provenant/import-extra/{}/extra", scope.attempt);
                self.git(&["update-ref", &extra_pin, &tip.to_string()])?;
            }
            crate::objects::publish_checkout(
                &git_executable,
                launch.worktree.repo(),
                crate::objects::BranchPublication {
                    branch: launch.branch.as_str(),
                    base,
                    launch_ref: None,
                    head: tip,
                    attempt: scope.attempt,
                    history: provenant_config::LaneHistory::default(),
                },
                // Record the planned tip before the branch CAS, as the writer
                // does, so the crash leaves a durable witness of this merge.
                true,
                |tip| settlement.set_publication_tip(tip),
            )?;
            if let Some(path) = stage_deletion {
                // The host undoes the addition between CAS and phase checkpoint.
                self.lane_git(&["rm", "--cached", "--", path])?;
            }
            if advance_after_publish {
                std::fs::write(self.writer.worktree.join("AGENTS.md"), "later writer\n")?;
                self.lane_git(&["add", "AGENTS.md"])?;
                self.commit(&self.writer.worktree, "later writer")?;
            }
            // Drop the process owner at the crash boundary before the phase
            // checkpoint. A fresh driver must safely replay publication.
            drop(settlement);
            clock.wait_until(provenant_core::MonoTime::from_micros(
                clock.mono_now().as_micros() + 120_000_000,
            ))?;
            // The claim is a zero-wait try_lock, and a sibling test's forked
            // child can briefly share the dropped lock's open file description
            // until it execs. Retry for about five seconds.
            let mut resumed = None;
            let (_, observation) = provenant_test_support::wait_for(
                "resumed settlement owner",
                Duration::from_secs(5),
                || {
                    let result = crate::settlement::Guard::claim_observed(&attempt, scope, &clock);
                    let retryable = matches!(
                        &result,
                        Ok((
                            None,
                            Some(
                                crate::settlement::ClaimRefusal::DriverLease
                                    | crate::settlement::ClaimRefusal::JournalLock
                            )
                        ))
                    );
                    let observation = match &result {
                        Ok((None, reason)) => format!("claim refused: {reason:?}"),
                        Ok((Some(_), _)) => "claimed".to_owned(),
                        Err(error) => format!("claim error: {error}"),
                    };
                    resumed = Some(result.map(|(driver, _)| driver));
                    (retryable, observation)
                },
                |(retryable, _)| !retryable,
            )?;
            settlement = resumed
                .ok_or("no claim attempted")??
                .ok_or_else(|| format!("resumed owner: {observation}"))?;
        }
        launch.terminal(
            &state,
            &attempt,
            &recovery,
            &mut settlement,
            crate::writer::TerminalPolicy {
                enforcement: &provenant_records::policy::Policy::default(),
                history: provenant_config::LaneHistory::default(),
                budget_stop,
                preservation_stop: None,
                work,
            },
        )?;
        let archive = attempt.open_verified_directory(OsStr::new("quarantine"))?;
        let manifest: serde_json::Value = serde_json::from_slice(
            &archive.read_bounded(OsStr::new("manifest.json"), RECORD_LIMIT)?,
        )?;
        assert_eq!(manifest["disposition"], "writer_settled");
        let terminal: writer::WriterTerminal = serde_json::from_slice(
            &attempt.read_bounded(OsStr::new("writer-terminal.json"), RECORD_LIMIT)?,
        )?;
        if advance_after_publish {
            assert_eq!(terminal.head, tip);
        }
        Ok(false)
    }
}

fn stopped_merge_stays_private(
    budget_stop: bool,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use provenant_confinement::{UtilityBudget, UtilityRuntime};
    use provenant_core::CancelToken;
    let fixture = PrepareFixture::new()?;
    let (attempt_path, temporary) = fixture.attempt_layout()?;
    std::fs::write(fixture.writer.worktree.join("conflict.txt"), "ours\n")?;
    fixture.lane_git(&["add", "conflict.txt"])?;
    fixture.commit(&fixture.writer.worktree, "ours")?;
    fixture.git(&["update-ref", "refs/remotes/origin/main", "refs/heads/lane"])?;
    fixture.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ])?;
    std::fs::write(fixture.writer.project.join("conflict.txt"), "theirs\n")?;
    fixture.git(&["add", "conflict.txt"])?;
    fixture.commit(&fixture.writer.project, "theirs")?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let output = provenant_os::fixture::git_command_at(&git)
        .env_clear()
        .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
        .current_dir(&fixture.writer.project)
        .args(["rev-parse", "HEAD"])
        .output()?;
    assert!(output.status.success());
    let theirs = String::from_utf8(output.stdout)?.trim().to_owned();
    let prepare_private =
        || -> std::result::Result<std::path::PathBuf, Box<dyn std::error::Error>> {
            let (attempt_path, temporary) = fixture.attempt_layout()?;
            let scratch = temporary.join("candidate-0");
            std::fs::create_dir_all(&scratch)?;
            let utility =
                UtilityRuntime::new(&git, fixture.root.join("home"), fixture.root.join("state"))?;
            let executor = SystemExecutor::new(1)?;
            let cancel = CancelToken::new();
            let repo = utility.open_repo(
                &executor,
                &fixture.writer.project,
                UtilityBudget::bounded(Duration::from_secs(5))?,
                &cancel,
            )?;
            let worktree = provenant_confinement::verify_worktree(&repo, &fixture.writer.worktree)?;
            let base = crate::objects::resolve_ref(&git, worktree.repo(), "refs/heads/lane")?;
            crate::objects::prepare_bound(
                &git,
                worktree.repo(),
                &Directory::open_anchor(&attempt_path)?,
                &scratch,
                "refs/heads/lane",
                base,
            )?;
            Ok(scratch)
        };
    fixture.terminal_via_inner("origin", None, false, false, budget_stop, || {
        let scratch = prepare_private()?;
        let output = provenant_os::fixture::git_command_at(&git)
            .env_clear()
            .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
            .env("GIT_DIR", scratch.join("git-common"))
            .env("GIT_COMMON_DIR", scratch.join("git-common"))
            .env("GIT_OBJECT_DIRECTORY", scratch.join("git-objects"))
            .env("GIT_WORK_TREE", &fixture.writer.worktree)
            .current_dir(&fixture.writer.worktree)
            .args(["merge", "--no-edit", &theirs])
            .output()?;
        assert!(!output.status.success(), "fixture merge must conflict");
        Ok(())
    })?;
    assert!(attempt_path.join("private-merge-retained.json").is_file());
    if budget_stop {
        let note: serde_json::Value =
            serde_json::from_slice(&std::fs::read(attempt_path.join("budget-commit.json"))?)?;
        assert!(
            note["note"]
                .as_str()
                .ok_or("note")?
                .contains("in-progress merge preserved")
        );
        let head = provenant_os::fixture::git_command_at(&git)
            .env_clear()
            .envs(fixture.environment.iter().map(|(k, v)| (k, v)))
            .current_dir(&fixture.writer.worktree)
            .args(["log", "-1", "--pretty=%s"])
            .output()?;
        assert!(head.status.success());
        assert_eq!(head.stdout, b"ours\n");
        assert_eq!(
            std::fs::read_to_string(temporary.join("candidate-0/git-common/MERGE_HEAD"))?.trim(),
            theirs
        );
    }
    let private_git = temporary.join("candidate-0/git-common");
    let private_index_before = std::fs::read(private_git.join("index"))?;
    let output = provenant_os::fixture::git_command_at(&git)
        .env_clear()
        .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
        .env("GIT_DIR", &private_git)
        .env("GIT_COMMON_DIR", &private_git)
        .env(
            "GIT_OBJECT_DIRECTORY",
            temporary.join("candidate-0/git-objects"),
        )
        .env("GIT_WORK_TREE", &fixture.writer.worktree)
        .current_dir(&fixture.writer.worktree)
        .args(["ls-files", "--unmerged"])
        .output()?;
    assert!(output.status.success());
    assert!(!output.stdout.is_empty());
    let private_unmerged = output.stdout;
    assert!(!private_unmerged.is_empty());
    let native_conflict = std::fs::read(fixture.writer.worktree.join("conflict.txt"))?;
    assert!(String::from_utf8_lossy(&native_conflict).contains("<<<<<<<"));
    let native_git_dir = fixture.writer.project.join(".git/worktrees/lane");
    let native_tree = worktree_git(&fixture, &git, &["write-tree"])?;
    let native_merge_head = native_git_dir.join("MERGE_HEAD");
    let native_merge_head_bytes = std::fs::read(&native_merge_head).ok();
    // A new attempt gets a clean private index. It must leave the first
    // attempt's imported conflict stages and merge metadata available to the host.
    let first_state = fixture.root.join("first-state");
    std::fs::rename(fixture.root.join("state"), &first_state)?;
    let first_scratch = crate::scratch_root(&first_state, crate::tests::exit().scope.attempt)
        .join("tmp/candidate-0");
    fixture.terminal(|| {
        let scratch = prepare_private()?;
        let run = |args: &[&str]| -> std::result::Result<std::process::Output, Box<dyn std::error::Error>> {
            Ok(provenant_os::fixture::git_command_at(&git)
                .env_clear()
                .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
                .env("GIT_DIR", scratch.join("git-common"))
                .env("GIT_COMMON_DIR", scratch.join("git-common"))
                .env("GIT_OBJECT_DIRECTORY", scratch.join("git-objects"))
                .env("GIT_WORK_TREE", &fixture.writer.worktree)
                .current_dir(&fixture.writer.worktree)
                .args(args)
                .output()?)
        };
        let unmerged = run(&["ls-files", "--unmerged"])?;
        assert!(unmerged.status.success() && unmerged.stdout.is_empty());
        assert!(!scratch.join("git-common/MERGE_HEAD").exists());
        let staged = run(&["diff", "--cached", "--quiet"])?;
        assert!(staged.status.success(), "fresh attempt inherited staged paths");
        Ok(())
    })?;
    let after_unmerged = provenant_os::fixture::git_command_at(&git)
        .env_clear()
        .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
        .current_dir(&fixture.writer.worktree)
        .args(["ls-files", "--unmerged"])
        .output()?;
    assert!(after_unmerged.status.success());
    assert!(after_unmerged.stdout.is_empty());
    assert_eq!(worktree_git(&fixture, &git, &["write-tree"])?, native_tree);
    assert_eq!(
        std::fs::read(first_scratch.join("git-common/index"))?,
        private_index_before
    );
    assert_eq!(
        std::fs::read_to_string(first_scratch.join("git-common/MERGE_HEAD"))?.trim(),
        theirs
    );
    assert_eq!(
        std::fs::read(fixture.writer.worktree.join("conflict.txt"))?,
        native_conflict
    );
    assert_eq!(
        std::fs::read(&native_merge_head).ok(),
        native_merge_head_bytes
    );
    Ok(())
}

/// A lane that commits a clean merge in its private Git view, as a lane which
/// merged the default branch and pushed does. Returns the fixture, a runner for
/// private-view Git, and the host's Git environment.
fn lane_with_committed_merge() -> std::result::Result<
    (
        PrepareFixture,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ),
    Box<dyn std::error::Error>,
> {
    // The lane view belongs to the attempt the fixture settles.
    lane_with_git_view(crate::tests::exit().scope.attempt)
}

fn lane_with_git_view(
    id: provenant_core::AttemptId,
) -> std::result::Result<
    (
        PrepareFixture,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ),
    Box<dyn std::error::Error>,
> {
    use provenant_confinement::{UtilityBudget, UtilityRuntime};
    use std::os::unix::fs::PermissionsExt;
    let fixture = PrepareFixture::new()?;
    fixture.git(&["update-ref", "refs/remotes/origin/main", "refs/heads/lane"])?;
    fixture.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ])?;
    std::fs::write(fixture.writer.project.join("theirs.txt"), "theirs\n")?;
    fixture.git(&["add", "theirs.txt"])?;
    fixture.commit(&fixture.writer.project, "theirs")?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let (attempt_path, temporary) = crate::tests::scratch_layout(&fixture.root.join("state"), id)?;
    let scratch = temporary.join("candidate-0");
    provenant_os::fixture::private_state_dir(&scratch)?;
    // The utility runtime refuses a home that group or others can reach.
    std::fs::set_permissions(
        fixture.root.join("home"),
        std::fs::Permissions::from_mode(0o700),
    )?;
    let utility = UtilityRuntime::new(&git, fixture.root.join("home"), fixture.root.join("state"))?;
    let executor = SystemExecutor::new(1)?;
    let cancel = CancelToken::new();
    let repo = utility.open_repo(
        &executor,
        &fixture.writer.project,
        UtilityBudget::bounded(Duration::from_secs(5))?,
        &cancel,
    )?;
    let worktree = provenant_confinement::verify_worktree(&repo, &fixture.writer.worktree)?;
    let base = crate::objects::resolve_ref(&git, worktree.repo(), "refs/heads/lane")?;
    crate::objects::prepare_bound(
        &git,
        worktree.repo(),
        &Directory::open_anchor(&attempt_path)?,
        &scratch,
        "refs/heads/lane",
        base,
    )?;
    Ok((fixture, attempt_path, scratch, git))
}

pub(crate) fn private_git(
    fixture: &PrepareFixture,
    scratch: &Path,
    git: &Path,
    args: &[&str],
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let output = provenant_os::fixture::git_command_at(git)
        .env_clear()
        .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
        .env("GIT_DIR", scratch.join("git-common"))
        .env("GIT_COMMON_DIR", scratch.join("git-common"))
        .env("GIT_OBJECT_DIRECTORY", scratch.join("git-objects"))
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            fixture.writer.project.join(".git/objects"),
        )
        .env("GIT_WORK_TREE", &fixture.writer.worktree)
        .current_dir(&fixture.writer.worktree)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub(crate) fn worktree_git(
    fixture: &PrepareFixture,
    git: &Path,
    args: &[&str],
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let output = provenant_os::fixture::git_command_at(git)
        .env_clear()
        .envs(fixture.environment.iter().map(|(key, value)| (key, value)))
        .current_dir(&fixture.writer.worktree)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Git {args:?} failed in {}: {}",
            fixture.writer.worktree.display(),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct BudgetStopCase {
    fixture: PrepareFixture,
    scratch: std::path::PathBuf,
    git: std::path::PathBuf,
    attempt: Directory,
    launch: writer::WriterLaunch,
    _leases: Vec<provenant_supervisor::custody::CustodyLease>,
}

fn budget_stop_case(
    write_scope: &[&str],
    sibling_live: bool,
) -> std::result::Result<BudgetStopCase, Box<dyn std::error::Error>> {
    use provenant_confinement::{UtilityBudget, UtilityRuntime};
    let current_scope = provenant_records::custody::Scope {
        attempt: provenant_core::AttemptId::from_bytes([4; 16]),
        generation: 1,
    };
    let (fixture, attempt_path, scratch, git) = lane_with_git_view(current_scope.attempt)?;
    let utility = UtilityRuntime::new(&git, fixture.root.join("home"), fixture.root.join("state"))?;
    let executor = SystemExecutor::new(1)?;
    let repo = utility.open_repo(
        &executor,
        &fixture.writer.project,
        UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let layout = utility.project_layout_for_common(
        &executor,
        repo.common_git_dir(),
        UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let worktree = provenant_confinement::verify_worktree(&repo, &fixture.writer.worktree)?;
    let base = crate::objects::resolve_ref(&git, worktree.repo(), "refs/heads/lane")?;
    let slot_path = fixture.root.join("custody-slot-budget");
    std::fs::create_dir_all(&slot_path)?;
    let slot = Directory::open_anchor(&slot_path)?;
    let attempt = Directory::open_anchor(&attempt_path)?;
    let mut request = crate::tests::input().request;
    request.task.profile.write_scope = write_scope.iter().map(|path| (*path).to_owned()).collect();
    crate::artifacts::seal(
        &attempt,
        "request.json",
        &crate::db::bytes(&request)?,
        crate::RECORD_LIMIT,
    )?;
    let binding = provenant_supervisor::custody::WriterBinding::from_verified(
        worktree.repo().root_dir(),
        worktree.repo().private_dir(),
        "refs/heads/lane",
        base,
    )?;
    let cancel = CancelToken::new();
    let acquire = |scope, binding| {
        let clock = tests::clock();
        Ok::<_, Box<dyn std::error::Error>>(
            provenant_supervisor::fixture::acquire_writer_with_binding(
                slot.try_clone()?,
                scope,
                binding,
                provenant_core::WaitBudget::cli(clock.mono_now(), 1)?,
                &cancel,
                &clock,
            )?,
        )
    };
    let mut leases = vec![acquire(current_scope, binding.clone())?];
    if sibling_live {
        let sibling_scope = provenant_records::custody::Scope {
            attempt: provenant_core::AttemptId::from_bytes([5; 16]),
            generation: 1,
        };
        leases.push(acquire(sibling_scope, binding.clone())?);
    }
    let launch = writer::WriterLaunch {
        worktree,
        branch: provenant_confinement::repo::GitRefName::new("refs/heads/lane")?,
        layout,
        executor_root: repo.root_path().to_path_buf(),
        executor_root_identity: repo.root_identity(),
        base,
        custody: Some((slot, binding)),
        facts: Default::default(),
    };
    Ok(BudgetStopCase {
        fixture,
        scratch,
        git,
        attempt,
        launch,
        _leases: leases,
    })
}

#[test]
fn budget_stop_does_not_commit_with_an_operation_in_the_candidate_registration()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let case = budget_stop_case(&[], false)?;
    let path = case.fixture.writer.worktree.join("unfinished.txt");
    std::fs::write(&path, "keep for recovery\n")?;
    let registration = case
        .scratch
        .join("git-common")
        .join(provenant_core::LANE_GIT_WORKTREES_DIR)
        .join(provenant_core::LANE_GIT_REGISTRATION);
    assert!(registration.is_dir(), "candidate Git uses its registration");
    std::fs::write(
        registration.join("CHERRY_PICK_HEAD"),
        format!("{}\n", case.launch.base),
    )?;

    let tip_before = private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["rev-parse", "HEAD"],
    )?;
    let index_before = private_git(&case.fixture, &case.scratch, &case.git, &["write-tree"])?;
    let result = case.launch.commit_budget_stop(&case.attempt)?;

    assert!(
        result.committed.is_none(),
        "unfinished operations must not commit"
    );
    assert!(result.note.contains("cherry-pick"), "{}", result.note);
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["rev-parse", "HEAD"]
        )?,
        tip_before,
        "the candidate branch stays unchanged"
    );
    assert_eq!(
        private_git(&case.fixture, &case.scratch, &case.git, &["write-tree"])?,
        index_before,
        "the candidate index stays unchanged"
    );
    assert_eq!(std::fs::read_to_string(path)?, "keep for recovery\n");
    Ok(())
}

fn advance_host_lane(
    case: &BudgetStopCase,
) -> std::result::Result<GitOid, Box<dyn std::error::Error>> {
    let fixture = &case.fixture;
    let git = &case.git;
    let project = fixture
        .writer
        .project
        .to_str()
        .ok_or("project path is not UTF-8")?;
    let host_tip = worktree_git(fixture, git, &["-C", project, "rev-parse", "HEAD"])?;
    if host_tip == case.launch.base.to_string() {
        return Err("fixture host branch did not advance beyond the lane base".into());
    }
    worktree_git(
        fixture,
        git,
        &[
            "update-ref",
            "refs/heads/lane",
            &host_tip,
            &case.launch.base.to_string(),
        ],
    )?;
    Ok(GitOid::parse(&host_tip)?)
}

/// A lane which merged the default branch and committed leaves HEAD, index and
/// files at the same commit once settlement publishes it.
#[test]
fn committed_merge_leaves_the_bound_worktree_clean_at_the_lane_tip()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (fixture, _attempt_path, scratch, git) = lane_with_committed_merge()?;
    let theirs = {
        let output = provenant_os::fixture::git_command_at(&git)
            .env_clear()
            .envs(fixture.environment.iter().map(|(k, v)| (k, v)))
            .current_dir(&fixture.writer.project)
            .args(["rev-parse", "HEAD"])
            .output()?;
        assert!(output.status.success());
        String::from_utf8(output.stdout)?.trim().to_owned()
    };
    fixture.terminal(|| {
        std::fs::write(fixture.writer.worktree.join("ours.txt"), "ours\n")?;
        private_git(&fixture, &scratch, &git, &["add", "ours.txt"])?;
        private_git(&fixture, &scratch, &git, &["commit", "-qm", "ours"])?;
        private_git(&fixture, &scratch, &git, &["merge", "--no-edit", &theirs])?;
        Ok(())
    })?;
    assert_eq!(
        worktree_git(&fixture, &git, &["status", "--porcelain"])?,
        ""
    );
    let head = worktree_git(&fixture, &git, &["rev-parse", "HEAD"])?;
    let lane = worktree_git(&fixture, &git, &["rev-parse", "refs/heads/lane"])?;
    assert_eq!(head, lane);
    assert_ne!(head, theirs);
    Ok(())
}

/// A lane which merged the default branch, pushed its branch and then ended
/// (as a `blocked` handoff does: settlement runs the same way whatever the
/// handoff says) leaves the files, index and HEAD at the pushed commit.
#[test]
fn pushed_lane_leaves_the_bound_worktree_clean_at_the_pushed_commit()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (fixture, _attempt_path, scratch, git) = lane_with_committed_merge()?;
    let theirs_tip = {
        let output = provenant_os::fixture::git_command_at(&git)
            .env_clear()
            .envs(fixture.environment.iter().map(|(k, v)| (k, v)))
            .current_dir(&fixture.writer.project)
            .args(["rev-parse", "HEAD"])
            .output()?;
        assert!(output.status.success());
        String::from_utf8(output.stdout)?.trim().to_owned()
    };
    let pushed = std::cell::RefCell::new(String::new());
    fixture.terminal(|| {
        std::fs::write(fixture.writer.worktree.join("ours.txt"), "ours\n")?;
        private_git(&fixture, &scratch, &git, &["add", "ours.txt"])?;
        private_git(&fixture, &scratch, &git, &["commit", "-qm", "ours"])?;
        private_git(
            &fixture,
            &scratch,
            &git,
            &["merge", "--no-edit", &theirs_tip],
        )?;
        private_git(
            &fixture,
            &scratch,
            &git,
            &["push", "-q", "origin", "HEAD:refs/heads/lane"],
        )?;
        *pushed.borrow_mut() = private_git(&fixture, &scratch, &git, &["rev-parse", "HEAD"])?;
        Ok(())
    })?;
    let pushed = pushed.into_inner();
    assert_eq!(
        worktree_git(&fixture, &git, &["status", "--porcelain"])?,
        ""
    );
    assert_eq!(
        worktree_git(&fixture, &git, &["rev-parse", "HEAD"])?,
        pushed
    );
    assert_eq!(
        worktree_git(&fixture, &git, &["rev-parse", "refs/heads/lane"])?,
        pushed
    );
    assert_eq!(
        worktree_git(&fixture, &git, &["ls-remote", "origin", "refs/heads/lane"])?
            .split_whitespace()
            .next(),
        Some(pushed.as_str())
    );
    Ok(())
}

/// When the lane's commits cannot be published, the bound worktree is back at
/// the commit the host holds, clean, and the settlement note names the lane's
/// commit and branch.
#[test]
fn unpublished_lane_leaves_the_worktree_clean_and_names_the_commit_and_branch()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (fixture, attempt_path, scratch, git) = lane_with_committed_merge()?;
    let wt = &fixture.writer.worktree;
    let base = worktree_git(&fixture, &git, &["rev-parse", "HEAD"])?;
    std::fs::write(wt.join("ours.txt"), "ours\n")?;
    private_git(&fixture, &scratch, &git, &["add", "ours.txt"])?;
    private_git(&fixture, &scratch, &git, &["commit", "-qm", "ours"])?;
    let tip = private_git(&fixture, &scratch, &git, &["rev-parse", "HEAD"])?;
    assert_ne!(tip, base);
    // The files carry the lane's commit while the host still holds the base.
    assert_eq!(
        worktree_git(&fixture, &git, &["status", "--porcelain"])?,
        "?? ours.txt"
    );
    let utility = provenant_confinement::UtilityRuntime::new(
        &git,
        fixture.root.join("home"),
        fixture.root.join("state"),
    )?;
    let executor = SystemExecutor::new(1)?;
    let repo = utility.open_repo(
        &executor,
        &fixture.writer.project,
        provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let layout = utility.project_layout_for_common(
        &executor,
        repo.common_git_dir(),
        provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let executor_root = repo.root_path().to_path_buf();
    let executor_root_identity = repo.root_identity();
    let launch = writer::WriterLaunch {
        worktree: provenant_confinement::verify_worktree(&repo, wt)?,
        branch: provenant_confinement::repo::GitRefName::new("refs/heads/lane")?,
        layout,
        executor_root,
        executor_root_identity,
        base: GitOid::parse(&base)?,
        custody: None,
        facts: Default::default(),
    };
    let note = launch.unpublish(&Directory::open_anchor(&attempt_path)?);
    assert!(note.contains(&tip), "{note}");
    assert!(note.contains("refs/heads/lane"), "{note}");
    assert_eq!(
        worktree_git(&fixture, &git, &["status", "--porcelain"])?,
        ""
    );
    assert_eq!(worktree_git(&fixture, &git, &["rev-parse", "HEAD"])?, base);
    assert!(!wt.join("ours.txt").exists());
    Ok(())
}

/// When the lane's commits cannot be published, its files move back, except
/// any file someone else changed, and they move forward again on publication.
#[test]
fn unpublished_lane_files_move_back_without_touching_foreign_edits()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::objects::worktree::{Stores, converge};
    let (fixture, attempt_path, scratch, git) = lane_with_committed_merge()?;
    let wt = &fixture.writer.worktree;
    std::fs::write(wt.join("base.txt"), "base\n")?;
    fixture.lane_git(&["add", "base.txt"])?;
    fixture.commit(wt, "base file")?;
    let base = worktree_git(&fixture, &git, &["rev-parse", "HEAD"])?;
    // Model a lane rebasing its private branch after the host advanced.
    std::fs::write(
        scratch.join("git-common/refs/heads/lane"),
        format!("{base}\n"),
    )?;
    std::fs::write(wt.join("added.txt"), "added\n")?;
    std::fs::write(wt.join("base.txt"), "changed\n")?;
    std::fs::write(wt.join("foreign.txt"), "lane\n")?;
    private_git(&fixture, &scratch, &git, &["add", "-A"])?;
    private_git(&fixture, &scratch, &git, &["commit", "-qm", "lane"])?;
    let tip = private_git(&fixture, &scratch, &git, &["rev-parse", "HEAD"])?;
    // Someone else edits a path the lane also committed.
    std::fs::write(wt.join("foreign.txt"), "someone else\n")?;
    let repo_source =
        crate::objects::bound_source(&Directory::open_anchor(&attempt_path)?)?.ok_or("source")?;
    let (base_oid, tip_oid) = (GitOid::parse(&base)?, GitOid::parse(&tip)?);
    let scratch_git = scratch.join("git-common");
    let objects = scratch.join("git-objects");
    let utility = provenant_confinement::UtilityRuntime::new(
        &git,
        fixture.root.join("home"),
        fixture.root.join("state"),
    )?;
    let executor = SystemExecutor::new(1)?;
    let repo = utility.open_repo(
        &executor,
        &fixture.writer.project,
        provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let verified = provenant_confinement::verify_worktree(&repo, wt)?;
    let stores = Stores {
        git_dir: &scratch_git,
        objects: Some(&objects),
    };
    let back = converge(&git, verified.repo(), &stores, tip_oid, base_oid)?;
    assert_eq!(back.moved, 2);
    assert_eq!(back.kept, ["foreign.txt"]);
    assert!(!wt.join("added.txt").exists());
    assert_eq!(std::fs::read_to_string(wt.join("base.txt"))?, "base\n");
    assert_eq!(
        std::fs::read_to_string(wt.join("foreign.txt"))?,
        "someone else\n"
    );
    drop(repo_source);
    Ok(())
}

#[test]
fn unpublish_is_noop_when_siblings_live() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let (fixture, attempt_path, scratch, git) =
        lane_with_git_view(provenant_core::AttemptId::from_bytes([22; 16]))?;
    let wt = &fixture.writer.worktree;
    let base = worktree_git(&fixture, &git, &["rev-parse", "HEAD"])?;
    std::fs::write(wt.join("ours.txt"), "ours\n")?;
    private_git(&fixture, &scratch, &git, &["add", "ours.txt"])?;
    private_git(&fixture, &scratch, &git, &["commit", "-qm", "ours"])?;
    let tip = private_git(&fixture, &scratch, &git, &["rev-parse", "HEAD"])?;
    assert_ne!(tip, base);

    let utility = provenant_confinement::UtilityRuntime::new(
        &git,
        fixture.root.join("home"),
        fixture.root.join("state"),
    )?;
    let executor = SystemExecutor::new(1)?;
    let repo = utility.open_repo(
        &executor,
        &fixture.writer.project,
        provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let layout = utility.project_layout_for_common(
        &executor,
        repo.common_git_dir(),
        provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
        &CancelToken::new(),
    )?;
    let executor_root = repo.root_path().to_path_buf();
    let executor_root_identity = repo.root_identity();

    let slot_path = fixture.root.join("custody-slot");
    std::fs::create_dir_all(&slot_path)?;
    let slot_dir = Directory::open_anchor(&slot_path)?;

    // Each real holder owns a slot-local attempt directory, named for its
    // attempt, and holder.lock.
    let current_slot = slot_path.join(attempt_path.file_name().ok_or("attempt name")?);
    std::fs::create_dir_all(&current_slot)?;
    let current_attempt = Directory::open_anchor(&current_slot)?;
    let current_holder_lock = current_attempt.try_lock(
        std::ffi::OsStr::new(provenant_supervisor::custody::HOLDER_LOCK),
        provenant_os::fs::LockMode::Exclusive,
    )?;
    std::fs::create_dir_all(slot_path.join("sibling"))?;
    let sibling_attempt = Directory::open_anchor(&slot_path.join("sibling"))?;
    let sibling_lock = sibling_attempt.try_lock(
        std::ffi::OsStr::new(provenant_supervisor::custody::HOLDER_LOCK),
        provenant_os::fs::LockMode::Exclusive,
    )?;

    let launch = writer::WriterLaunch {
        worktree: provenant_confinement::verify_worktree(&repo, wt)?,
        branch: provenant_confinement::repo::GitRefName::new("refs/heads/lane")?,
        layout,
        executor_root,
        executor_root_identity,
        base: GitOid::parse(&base)?,
        custody: Some((
            slot_dir,
            provenant_supervisor::custody::WriterBinding::read_only(),
        )),
        facts: Default::default(),
    };
    let note = launch.unpublish(&Directory::open_anchor(&attempt_path)?);
    assert!(note.contains("shared worktree left intact"), "{note}");
    assert!(wt.join("ours.txt").exists());
    drop(sibling_lock);
    let note = launch.unpublish(&Directory::open_anchor(&attempt_path)?);
    assert!(note.contains("worktree restored"), "{note}");
    assert!(!wt.join("ours.txt").exists());
    drop(current_holder_lock);
    Ok(())
}

#[test]
fn budget_stop_commit_preserves_sibling_edits_and_commits()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    // Each case has a fresh attempt so its sealed request remains immutable.
    let sibling_unscoped =
        budget_stop_case(&[], true).map_err(|e| format!("unscoped fixture: {e}"))?;
    let wt = &sibling_unscoped.fixture.writer.worktree;
    std::fs::write(wt.join("ours.txt"), "our edit\n")?;
    std::fs::write(wt.join("sibling.txt"), "sibling edit\n")?;
    let base = sibling_unscoped.launch.base;
    let result = sibling_unscoped
        .launch
        .commit_budget_stop(&sibling_unscoped.attempt)
        .map_err(|e| format!("sibling_unscoped commit: {e}"))?;
    assert!(result.committed.is_none());
    assert!(result.note.contains("no owned paths"));
    assert!(matches!(
        result.leftover.as_ref(),
        Some(writer::BudgetLeftover::SharedUnscoped { paths })
            if paths.contains(&"ours.txt".to_owned()) && paths.contains(&"sibling.txt".to_owned())
    ));
    assert_eq!(
        private_git(
            &sibling_unscoped.fixture,
            &sibling_unscoped.scratch,
            &sibling_unscoped.git,
            &["rev-parse", "HEAD"]
        )?,
        base.to_string()
    );
    assert_eq!(std::fs::read_to_string(wt.join("ours.txt"))?, "our edit\n");
    assert_eq!(
        std::fs::read_to_string(wt.join("sibling.txt"))?,
        "sibling edit\n"
    );

    let outside_scope =
        budget_stop_case(&["declared.txt"], true).map_err(|e| format!("outside fixture: {e}"))?;
    let wt = &outside_scope.fixture.writer.worktree;
    std::fs::write(wt.join("outside.txt"), "outside declared paths\n")?;
    let result = outside_scope
        .launch
        .commit_budget_stop(&outside_scope.attempt)
        .map_err(|e| format!("outside_scope commit: {e}"))?;
    assert!(result.committed.is_none());
    assert!(
        result
            .note
            .contains("dirty files exist only outside declared paths"),
        "{}",
        result.note
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("outside.txt"))?,
        "outside declared paths\n"
    );

    let sibling_scoped =
        budget_stop_case(&["ours.txt"], true).map_err(|e| format!("scoped fixture: {e}"))?;
    let wt = &sibling_scoped.fixture.writer.worktree;
    std::fs::write(wt.join("ours.txt"), "our edit\n")?;
    std::fs::write(wt.join("sibling.txt"), "sibling edit\n")?;
    let base = sibling_scoped.launch.base;
    let result = sibling_scoped
        .launch
        .commit_budget_stop(&sibling_scoped.attempt)
        .map_err(|e| format!("sibling_scoped commit: {e}"))?;
    let committed = result
        .committed
        .ok_or("expected path-scoped budget commit")?;
    assert_eq!(committed.paths, vec!["ours.txt".to_owned()]);
    let own_tip = private_git(
        &sibling_scoped.fixture,
        &sibling_scoped.scratch,
        &sibling_scoped.git,
        &["rev-parse", "HEAD"],
    )?;
    assert!(own_tip.starts_with(&committed.sha));
    assert_eq!(
        private_git(
            &sibling_scoped.fixture,
            &sibling_scoped.scratch,
            &sibling_scoped.git,
            &["rev-parse", "HEAD^"],
        )?,
        base.to_string()
    );
    assert_eq!(
        private_git(
            &sibling_scoped.fixture,
            &sibling_scoped.scratch,
            &sibling_scoped.git,
            &["show", "HEAD:ours.txt"],
        )?,
        "our edit"
    );
    assert!(
        private_git(
            &sibling_scoped.fixture,
            &sibling_scoped.scratch,
            &sibling_scoped.git,
            &["cat-file", "-e", "HEAD:sibling.txt"],
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("sibling.txt"))?,
        "sibling edit\n"
    );

    // The caller's own live holder is excluded, so an unscoped lone lane can
    // still commit its files when there is no sibling holder.
    let lone = budget_stop_case(&[], false).map_err(|e| format!("lone fixture: {e}"))?;
    let wt = &lone.fixture.writer.worktree;
    std::fs::write(wt.join("lone.txt"), "lone edit\n")?;
    let result = lone
        .launch
        .commit_budget_stop(&lone.attempt)
        .map_err(|e| format!("lone commit: {e}"))?;
    let committed = result.committed.ok_or("expected commit for lone lane")?;
    assert_eq!(committed.paths, vec!["lone.txt".to_owned()]);
    assert!(
        private_git(
            &lone.fixture,
            &lone.scratch,
            &lone.git,
            &["show", "HEAD:lone.txt"]
        )?
        .contains("lone edit")
    );
    Ok(())
}

#[test]
fn budget_stop_keeps_unscoped_work_after_a_live_sibling_and_host_advance()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let case = budget_stop_case(&[], true)?;
    let wt = &case.fixture.writer.worktree;
    let host_tip = advance_host_lane(&case)?;
    std::fs::write(wt.join("sibling.txt"), "staged sibling A\n")?;
    private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["add", "sibling.txt"],
    )?;
    std::fs::write(wt.join("sibling.txt"), "worktree sibling B\n")?;
    std::fs::write(wt.join("ours.txt"), "unscoped lane edit\n")?;
    let lane_tip_before = private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["rev-parse", "HEAD"],
    )?;
    let index_tree_before = private_git(&case.fixture, &case.scratch, &case.git, &["write-tree"])?;
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["show", ":sibling.txt"]
        )?,
        "staged sibling A"
    );

    let result = case.launch.commit_budget_stop(&case.attempt)?;
    assert!(result.committed.is_none());
    assert!(result.note.contains("no owned paths"));
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["rev-parse", "HEAD"]
        )?,
        lane_tip_before
    );
    assert_eq!(
        private_git(&case.fixture, &case.scratch, &case.git, &["write-tree"])?,
        index_tree_before
    );
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["show", ":sibling.txt"]
        )?,
        "staged sibling A"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("sibling.txt"))?,
        "worktree sibling B\n"
    );
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["rev-parse", "refs/heads/lane"]
        )?,
        lane_tip_before
    );
    assert_eq!(
        worktree_git(&case.fixture, &case.git, &["rev-parse", "refs/heads/lane"])?,
        host_tip.to_string()
    );
    Ok(())
}

#[test]
fn budget_stop_keeps_unscoped_work_after_sibling_exits()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let case = budget_stop_case(&[], false)?;
    let (slot, binding) = case.launch.custody.as_ref().ok_or("writer custody")?;
    let sibling_scope = provenant_records::custody::Scope {
        attempt: provenant_core::AttemptId::from_bytes([6; 16]),
        generation: 1,
    };
    let clock = tests::clock();
    let cancel = CancelToken::new();
    provenant_supervisor::fixture::acquire_writer_with_binding(
        slot.try_clone()?,
        sibling_scope,
        binding.clone(),
        provenant_core::WaitBudget::cli(clock.mono_now(), 1)?,
        &cancel,
        &clock,
    )?
    .withdraw_unlaunched()?;

    let wt = &case.fixture.writer.worktree;
    std::fs::write(wt.join("ours.txt"), "lane edit\n")?;
    std::fs::write(wt.join("sibling.txt"), "sibling edit\n")?;
    let result = case.launch.commit_budget_stop(&case.attempt)?;
    assert!(result.committed.is_none());
    assert!(matches!(
        result.leftover.as_ref(),
        Some(writer::BudgetLeftover::SharedUnscoped { paths })
            if paths.contains(&"ours.txt".to_owned()) && paths.contains(&"sibling.txt".to_owned())
    ));
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["rev-parse", "HEAD"],
        )?,
        case.launch.base.to_string()
    );
    assert_eq!(std::fs::read_to_string(wt.join("ours.txt"))?, "lane edit\n");
    assert_eq!(
        std::fs::read_to_string(wt.join("sibling.txt"))?,
        "sibling edit\n"
    );
    Ok(())
}

#[test]
fn budget_commit_keeps_its_private_base_and_staged_paths_after_host_advance()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let case = budget_stop_case(&["ours.txt"], true)?;
    let wt = &case.fixture.writer.worktree;
    let _host_tip = advance_host_lane(&case)?;
    std::fs::write(wt.join("sibling.txt"), "staged sibling A\n")?;
    private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["add", "sibling.txt"],
    )?;
    std::fs::write(wt.join("sibling.txt"), "worktree sibling B\n")?;
    std::fs::write(wt.join("ours.txt"), "owned lane edit\n")?;

    let result = case.launch.commit_budget_stop(&case.attempt)?;
    let committed = result.committed.ok_or("expected scoped budget commit")?;
    assert_eq!(committed.paths, vec!["ours.txt".to_owned()]);
    let own_tip = private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["rev-parse", "HEAD"],
    )?;
    assert!(own_tip.starts_with(&committed.sha));
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["rev-parse", "HEAD^"]
        )?,
        case.launch.base.to_string()
    );
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["show", ":sibling.txt"]
        )?,
        "staged sibling A"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("sibling.txt"))?,
        "worktree sibling B\n"
    );
    let status = private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["status", "--porcelain"],
    )?;
    assert!(
        status.lines().any(|line| line == "AM sibling.txt"),
        "{status}"
    );
    Ok(())
}

#[test]
fn budget_commit_oid_names_its_own_commit_after_host_advance()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let case = budget_stop_case(&["ours.txt"], true)?;
    let wt = &case.fixture.writer.worktree;
    let host_tip = advance_host_lane(&case)?;
    std::fs::write(wt.join("sibling.txt"), "sibling staged version\n")?;
    private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["add", "sibling.txt"],
    )?;
    std::fs::write(wt.join("sibling.txt"), "sibling working version\n")?;
    std::fs::write(wt.join("ours.txt"), "owned lane edit\n")?;
    let result = case.launch.commit_budget_stop(&case.attempt)?;
    let committed = result.committed.ok_or("expected budget commit")?;
    let own_tip = private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["rev-parse", "HEAD"],
    )?;
    assert!(own_tip.starts_with(&committed.sha));
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["rev-parse", "HEAD^"],
        )?,
        case.launch.base.to_string()
    );
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["show", "HEAD:ours.txt"],
        )?,
        "owned lane edit"
    );
    assert!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["cat-file", "-e", "HEAD:sibling.txt"],
        )
        .is_err()
    );
    assert_eq!(
        private_git(
            &case.fixture,
            &case.scratch,
            &case.git,
            &["show", ":sibling.txt"],
        )?,
        "sibling staged version"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("sibling.txt"))?,
        "sibling working version\n"
    );
    assert_eq!(
        worktree_git(&case.fixture, &case.git, &["rev-parse", "refs/heads/lane"])?,
        host_tip.to_string()
    );
    Ok(())
}

#[test]
fn staged_snapshot_survives_worktree_restore_and_sibling_launch()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let case = budget_stop_case(&[], false)?;
    let wt = &case.fixture.writer.worktree;
    std::fs::write(wt.join("snapshot.txt"), "staged snapshot\n")?;
    private_git(
        &case.fixture,
        &case.scratch,
        &case.git,
        &["add", "snapshot.txt"],
    )?;
    // This path is absent at HEAD, so removing it restores the working tree to
    // the base while the attempt's staged snapshot remains in its private index.
    std::fs::remove_file(wt.join("snapshot.txt"))?;
    assert_eq!(
        case.launch.private_staged_paths(&case.attempt)?,
        vec!["snapshot.txt".to_owned()]
    );

    let (sibling_path, sibling_temporary) = crate::tests::scratch_layout(
        &case.fixture.root.join("state"),
        provenant_core::AttemptId::from_bytes([31; 16]),
    )?;
    let sibling_scratch = sibling_temporary.join("candidate-0");
    std::fs::create_dir_all(&sibling_scratch)?;
    let sibling_attempt = Directory::open_anchor(&sibling_path)?;
    crate::objects::prepare_bound(
        &case.git,
        case.launch.worktree.repo(),
        &sibling_attempt,
        &sibling_scratch,
        case.launch.branch.as_str(),
        case.launch.base,
    )?;
    assert!(
        case.launch
            .private_staged_paths(&sibling_attempt)?
            .is_empty()
    );
    assert_eq!(
        case.launch.private_staged_paths(&case.attempt)?,
        vec!["snapshot.txt".to_owned()]
    );
    Ok(())
}

/// A prepared host whose Git prints `bytes` of output for any call containing
/// `pattern`, once prepared. Every other call goes to the real Git. Preparing
/// lists worktrees too, so the fake stays inert until the flag file exists.
fn oversize_host(
    pattern: &str,
    bytes: usize,
) -> std::result::Result<(PrepareFixture, HostDeliveryContext), Box<dyn std::error::Error>> {
    let mut fixture = PrepareFixture::new()?;
    let git = fixture.root.join("oversize-git");
    let payload = fixture.root.join("oversize-output");
    let flag = fixture.root.join("oversize-enabled");
    std::fs::write(&payload, vec![b'a'; bytes])?;
    let real_git = provenant_os::git::git_executable().ok_or("git executable")?;
    fixture.executable(
        &git,
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n*'{pattern}'*)\nif [ -e '{}' ]; then cat '{}'; exit 0; fi;;\nesac\nexec '{}' \"$@\"\n",
            flag.display(),
            payload.display(),
            real_git.display()
        ),
    )?;
    fixture
        .environment
        .push(("PROVENANT_GIT".into(), git.into_os_string()));
    let host = fixture.prepare()?;
    std::fs::write(&flag, b"")?;
    Ok((fixture, host))
}

pub(super) fn registered_landed_writer_fixture(
    fixture: &PrepareFixture,
) -> std::result::Result<ExecutionContext, Box<dyn std::error::Error>> {
    struct Free;
    impl provenant_confinement::worktrees::WorkerObserver for Free {
        fn observe_roots(
            &self,
            roots: &[std::path::PathBuf],
        ) -> std::collections::BTreeMap<
            std::path::PathBuf,
            provenant_confinement::worktrees::Occupancy,
        > {
            roots
                .iter()
                .cloned()
                .map(|root| (root, provenant_confinement::worktrees::Occupancy::Available))
                .collect()
        }
    }
    use provenant_core::{CancelToken, Clock, RootInputs};
    use provenant_os::clock::SystemClock;
    let mut execution = tests::context(&fixture.root)?;
    let mut inputs = RootInputs::new(fixture.root.join("home"), fixture.root.join("checkout"));
    inputs.state_dir = Some(execution.state_root.as_path().into());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    std::fs::create_dir_all(roots.state.as_path())?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        roots.state.as_path(),
        std::fs::Permissions::from_mode(0o700),
    )?;
    let clock = SystemClock;
    let cancel = CancelToken::new();
    execution.project_id = provenant_confinement::worktrees::with_context(
        &roots,
        &fixture.root.join("home"),
        &fixture.writer.project,
        &clock,
        &cancel,
        |context| {
            let context = provenant_confinement::worktrees::WorktreeContext {
                workers: &Free,
                ..*context
            };
            let owner = provenant_confinement::worktrees::WorktreeOwner {
                attempt_id: None,
                operation_id: None,
                branch: "lane".into(),
                base: String::new(),
                host: provenant_core::HostId::from_bytes([3; 16]),
                created_at: clock
                    .wall_now()
                    .map_err(|_| provenant_confinement::worktrees::WorktreeError::InvalidOutput)?,
                origin: provenant_confinement::worktrees::WorktreeOrigin::Adopted,
                label: None,
                reference: None,
            };
            let head = provenant_confinement::run_utility(
                context.executor,
                provenant_confinement::GitRead::RevParseHead,
                context.repo,
                context.utility,
                context.utility_budget,
                &cancel,
            )?;
            let owner = provenant_confinement::worktrees::WorktreeOwner {
                base: String::from_utf8_lossy(&head.stdout.bytes).trim().into(),
                ..owner
            };
            provenant_confinement::worktrees::save_owner(
                &provenant_confinement::repo::verify_worktree(
                    context.repo,
                    &fixture.writer.worktree,
                )?,
                &owner,
            )?;
            Ok(context.binding.project_id())
        },
    )?;
    assert_eq!(fixture.writer.custody_project, Some(execution.project_id));
    Ok(execution)
}

#[derive(Clone, Copy)]
enum LandedWriterFenceCase {
    Terminal,
    Nonterminal,
    WrongScope,
    WrongWriter,
    WrongAttempt,
    MissingQuarantine,
}

fn landed_writer_fence_fixture(
    case: LandedWriterFenceCase,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use provenant_os::fs::Directory;
    use provenant_supervisor::custody::{self, WriterBinding};
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let scope = RunStore::scope(&record);
    let attempt = store.attempt_dir(id, false)?;
    if !matches!(case, LandedWriterFenceCase::Nonterminal) {
        let mut exit = tests::exit();
        exit.scope = scope;
        tests::seal_observation(&store, &input, &exit)?;
        store.publish_terminal(id, record.revision, &tests::publication(), &exit, &call)?;
    }
    if !matches!(case, LandedWriterFenceCase::MissingQuarantine) {
        let archive = artifacts::subdir(&attempt, std::ffi::OsStr::new("quarantine"), true)?;
        artifacts::seal(
            &archive,
            "manifest.json",
            &serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "scope": scope,
                "kind": "quarantine_manifest",
            }))?,
            RECORD_LIMIT,
        )?;
    }
    let mut launch = crate::prepare_writer(
        &fixture.writer,
        &store.writer_registry,
        execution.project_id,
    )?;
    let binding = WriterBinding::from_verified(
        launch.worktree.repo().root_dir(),
        launch.worktree.repo().private_dir(),
        launch.branch.as_str(),
        launch.base,
    )?;
    let directory = launch.custody.take().ok_or("writer custody")?.0;
    drop(provenant_supervisor::fixture::acquire_writer_with_binding(
        directory,
        scope,
        binding,
        call.lock_budget(),
        &cancel,
        &clock,
    )?);
    let reservation = store
        .writer_registry
        .join("worktrees")
        .join(execution.project_id.to_string())
        .join(provenant_confinement::worktrees::state_dir_name(
            &fixture.writer.worktree,
        ))
        .join(scope.attempt.to_string())
        .join("reservation.json");
    let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&reservation)?)?;
    let metadata = attempt.metadata()?;
    value["launch_state"] = "never_spawned".into();
    value["unresolved_cleanup"] = false.into();
    value["census_incomplete"] = false.into();
    value["attempt_device"] = metadata.device.into();
    value["attempt_inode"] = metadata.inode.into();
    match case {
        LandedWriterFenceCase::WrongScope => {
            value["scope"]["generation"] = (scope.generation + 1).into();
        }
        LandedWriterFenceCase::WrongWriter => {
            value["binding"]["branch"] = "refs/heads/other".into();
        }
        LandedWriterFenceCase::WrongAttempt => {
            value["attempt_inode"] = (metadata.inode + 1).into();
        }
        _ => {}
    }
    std::fs::write(&reservation, serde_json::to_vec(&value)?)?;
    let before = std::fs::read(&reservation)?;
    let recovery = custody::acquire_recovery(
        Directory::open_anchor(
            reservation
                .parent()
                .and_then(std::path::Path::parent)
                .ok_or("custody directory")?,
        )?,
        scope,
        call.lock_budget(),
        &cancel,
        &clock,
    )?;
    let result = store.settle_landed_writer(recovery, &call);
    if matches!(case, LandedWriterFenceCase::Terminal) {
        result?;
        assert!(!reservation.exists());
        assert!(reservation.with_file_name("settlement.json").is_file());
        assert!(artifacts::read_sealed(&attempt, "release.json", RECORD_LIMIT)?.is_some());
        assert!(matches!(
            store.record(id, &call)?.state,
            AttemptState::Terminal { .. }
        ));
    } else {
        assert!(result.is_err());
        assert_eq!(std::fs::read(&reservation)?, before);
        if !matches!(case, LandedWriterFenceCase::WrongAttempt) {
            assert!(artifacts::read_sealed(&attempt, "release.json", RECORD_LIMIT)?.is_none());
        }
    }
    assert!(fixture.writer.worktree.exists());
    Ok(())
}

mod host_commands;
mod integration;
mod prepare;
mod remote_delivery;
mod restart;
mod settlement;
