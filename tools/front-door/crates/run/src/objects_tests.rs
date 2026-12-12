//! Behavioural tests of private lane Git and Git's receive quarantine.
#![allow(clippy::disallowed_methods)]
use super::verify_graph;
use provenant_config::LaneHistory;
use provenant_confinement::{UtilityBudget, UtilityRuntime, VerifiedWorktree};
use provenant_core::{AttemptId, CancelToken, GitOid};
use provenant_os::{
    exec::{ExecOptions, ExecOutcome, Executor, SystemExecutor, Termination},
    fs::Directory,
};
use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};
type TestResult<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// Most object tests drive publication directly and have no settlement driver
/// to checkpoint into. The resume tests call `super::publish_branch` themselves
/// with a recorded tip.
fn publish_plain(
    git: &Path,
    repo: &provenant_confinement::repo::VerifiedRepo,
    publication: super::BranchPublication<'_>,
) -> crate::Result<super::Published> {
    super::publish_branch(git, repo, publication, |_, _| Ok(()))
}

#[test]
fn private_view_binding_refuses_replaced_directories_and_foreign_paths() -> TestResult {
    for component in ["", "git-common", "git-objects"] {
        let mut fixture = Fixture::new("sha1")?;
        let (attempt, scratch) = fixture.overlay()?;
        let target = scratch.join(component);
        fs::rename(&target, fixture.root.join("retained-view"))?;
        fs::create_dir(&target)?;
        if component.is_empty() {
            fs::create_dir(target.join("git-common"))?;
            fs::create_dir(target.join("git-objects"))?;
        }
        assert!(super::bound_source(&attempt).is_err(), "{component}");
        fixture.assert_not_published();
    }
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, scratch) = fixture.overlay()?;
    let other_id = AttemptId::from_bytes([9; 16]);
    let (other_attempt, other_temporary) = crate::tests::scratch_layout(&fixture.state, other_id)?;
    fs::create_dir_all(other_temporary.join("candidate-0/git-common"))?;
    fs::create_dir(other_temporary.join("candidate-0/git-objects"))?;
    assert!(
        super::bind(&Directory::open_anchor(&other_attempt)?, &scratch).is_err(),
        "a view bound to another attempt's record must be refused"
    );
    Ok(())
}

#[test]
fn private_view_refuses_incomplete_identity_versions() -> TestResult {
    for version in [1, 2, 3] {
        let temp = tempfile::tempdir()?;
        let state = fs::canonicalize(temp.path())?;
        let (attempt_path, temporary) =
            crate::tests::scratch_layout(&state, AttemptId::from_bytes([12; 16]))?;
        fs::create_dir_all(temporary.join("candidate-0/git-common"))?;
        fs::create_dir(temporary.join("candidate-0/git-objects"))?;
        let attempt = Directory::open_anchor(&attempt_path)?;
        crate::artifacts::seal(
            &attempt,
            "writer-objects.json",
            &crate::db::bytes(
                &serde_json::json!({ "schema_version": version, "candidate": "candidate-0" }),
            )?,
            crate::RECORD_LIMIT,
        )?;
        assert!(super::bound_source(&attempt).is_err(), "version {version}");
    }
    Ok(())
}

#[test]
fn private_view_refuses_shared_objects_as_an_import_source() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let info = fixture.common_objects().join("info");
    let sentinel = info.join("commit-graph");
    fs::write(&sentinel, b"host-owned accelerator")?;
    assert!(
        super::settle(
            &fixture.git,
            fixture.worktree.repo(),
            Some(&Directory::open_anchor(&fixture.common_objects())?),
            fixture.head
        )
        .is_err()
    );
    assert_eq!(fs::read(&sentinel)?, b"host-owned accelerator");
    fixture.assert_not_published();
    Ok(())
}

#[test]
fn private_view_restarts_import_and_publication_in_shallow_repositories() -> TestResult {
    for format in ["sha1", "sha256"] {
        let mut fixture = Fixture::new(format)?;
        fs::write(
            fixture.project.join(".git/shallow"),
            format!("{}\n", fixture.base),
        )?;
        let (attempt, _) = fixture.overlay()?;
        for checkpoint in 0..4 {
            // Reopen from the durable binding at each restart, including after
            // import and publication removed the attempt's temporary ref.
            let source = super::bound_source(&attempt)?.ok_or("private view")?;
            let head = super::private_tip(&source, "refs/heads/lane")?;
            super::settle(
                &fixture.git,
                fixture.worktree.repo(),
                Some(&source.objects),
                head,
            )?;
            if checkpoint >= 2 {
                publish_plain(
                    &fixture.git,
                    fixture.worktree.repo(),
                    super::BranchPublication {
                        branch: "refs/heads/lane",
                        base: fixture.base,
                        launch_ref: None,
                        head,
                        attempt: fixture.import_attempt,
                        history: LaneHistory::default(),
                    },
                )?;
            }
            let expected = if checkpoint >= 2 { head } else { fixture.base };
            assert_eq!(
                super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
                expected
            );
            let staging = fixture.project.join(".git");
            assert!(
                !fs::read_dir(staging)?.any(|entry| entry.is_ok_and(|entry| entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b"tmp-provenant-import-")))
            );
        }
    }
    Ok(())
}

#[test]
fn private_view_recovers_after_import_and_publication_acknowledgement_failures() -> TestResult {
    for format in ["sha1", "sha256"] {
        let mut fixture = Fixture::new(format)?;
        let (attempt, _) = fixture.overlay()?;
        let wrapper = fixture.root.join("interrupted-git");
        // Return failure after Git successfully receives the objects. Settlement
        // has not recorded import success, but the staging ref now retains them.
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n'{}' \"$@\" || exit $?\nfor arg do\ncase \"$arg\" in push) exit 1;; esac\ndone\n",
                fixture.git.display()
            ),
        )?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
        let source = super::bound_source(&attempt)?.ok_or("private view")?;
        assert!(
            super::settle(
                &wrapper,
                fixture.worktree.repo(),
                Some(&source.objects),
                fixture.head
            )
            .is_err()
        );
        let stage = super::import_pin(fixture.import_attempt, fixture.head);
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), &stage)?,
            fixture.head
        );
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
            fixture.base
        );
        drop(source);
        let source = super::bound_source(&attempt)?.ok_or("reopened view")?;
        super::settle(
            &fixture.git,
            fixture.worktree.repo(),
            Some(&source.objects),
            fixture.head,
        )?;
        // Refuse only cleanup: the branch CAS has succeeded when this fails.
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nfor arg do\ncase \"$arg\" in -d) exit 1;; esac\ndone\nexec '{}' \"$@\"\n",
                fixture.git.display()
            ),
        )?;
        assert!(
            publish_plain(
                &wrapper,
                fixture.worktree.repo(),
                super::BranchPublication {
                    branch: "refs/heads/lane",
                    base: fixture.base,
                    launch_ref: None,
                    head: fixture.head,
                    attempt: fixture.import_attempt,
                    history: LaneHistory::default(),
                },
            )
            .is_err()
        );
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
            fixture.head
        );
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), &stage)?,
            fixture.head
        );
        publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: fixture.base,
                launch_ref: None,
                head: fixture.head,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
        )?;
        assert!(super::resolve_ref(&fixture.git, fixture.worktree.repo(), &stage).is_err());
    }
    Ok(())
}

#[test]
fn foreign_alternates_are_refused_without_importing_foreign_objects() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let foreign = fixture.root.join("foreign-objects");
    fs::rename(&fixture.source, &foreign)?;
    fs::create_dir_all(fixture.source.join("info"))?;
    fs::write(
        fixture.source.join("info/alternates"),
        format!("{}\n", foreign.display()),
    )?;
    assert!(matches!(
        fixture.import(),
        Err(crate::RunError::Validation(
            "lane object alternates are untrusted"
        ))
    ));
    fixture.assert_not_published();
    Ok(())
}

#[test]
fn symlinked_pack_directory_is_refused_without_importing_objects() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let pack = fixture.pack()?;
    let packs = pack.parent().ok_or("pack parent")?;
    let foreign = fixture.root.join("foreign-packs");
    fs::rename(packs, &foreign)?;
    symlink(&foreign, packs)?;
    assert!(matches!(
        fixture.import(),
        Err(crate::RunError::Validation(
            "lane object store contains a symlink or special file"
        ))
    ));
    fixture.assert_not_published();
    Ok(())
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    git: PathBuf,
    project: PathBuf,
    lane: PathBuf,
    source: PathBuf,
    worktree: VerifiedWorktree,
    import_attempt: AttemptId,
    base: GitOid,
    head: GitOid,
    base_blob: GitOid,
    blob: GitOid,
}

fn git(
    executable: &Path,
    home: &Path,
    cwd: &Path,
    objects: Option<&Path>,
    args: &[&str],
) -> TestResult<Output> {
    let mut command = provenant_os::fixture::git_command_at(executable);
    command
        .env_clear()
        .envs(provenant_os::fixture::fixture_git_settings())
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .current_dir(cwd);
    if let Some(objects) = objects {
        command.env("GIT_OBJECT_DIRECTORY", objects);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "Git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output)
}

fn oid(output: Output) -> TestResult<GitOid> {
    Ok(GitOid::parse(std::str::from_utf8(&output.stdout)?.trim())?)
}

fn object_path(directory: &Path, oid: GitOid) -> PathBuf {
    let oid = oid.to_string();
    directory.join(&oid[..2]).join(&oid[2..])
}

impl Fixture {
    fn new(format: &str) -> TestResult<Self> {
        Self::in_state(format, "state")
    }

    /// A fixture whose state directory has the given name, so every scratch
    /// path under it does too.
    fn in_state(format: &str, state_name: &str) -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let home = root.join("home");
        let project = root.join("project");
        let lane = root.join("lane");
        let source = root.join("private-objects");
        let staging = root.join("host-staging");
        let state = root.join(state_name);
        for path in [&home, &project, &source, &staging] {
            fs::create_dir(path)?;
        }
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        provenant_os::fixture::private_state_dir(&state)?;
        let executable =
            provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?;
        let host_git = |args: &[&str]| git(&executable, &home, &project, None, args);
        host_git(&[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ])?;
        fs::write(project.join("file"), "trusted base blob\n")?;
        host_git(&["add", "file"])?;
        host_git(&["commit", "-qm", "base"])?;
        let base = oid(host_git(&["rev-parse", "HEAD"])?)?;
        let base_blob = oid(host_git(&["rev-parse", "HEAD:file"])?)?;
        host_git(&[
            "worktree",
            "add",
            "-qb",
            "lane",
            lane.to_str().ok_or("lane path is not UTF-8")?,
        ])?;
        fs::create_dir(source.join("info"))?;
        fs::write(
            source.join("info/alternates"),
            format!(
                "{}\n",
                super::quote_alternate(&project.join(".git/objects"))
            ),
        )?;
        let runtime = UtilityRuntime::new(&executable, &home, &state)?;
        let executor = SystemExecutor::new(1)?;
        let repo = runtime.open_repo(
            &executor,
            &project,
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        )?;
        let worktree = provenant_confinement::verify_worktree(&repo, &lane)?;
        fs::write(lane.join("file"), "private lane blob\n")?;
        let private_git = |args: &[&str]| git(&executable, &home, &lane, Some(&source), args);
        private_git(&["add", "file"])?;
        private_git(&["commit", "-qm", "lane commit"])?;
        let head = oid(private_git(&["rev-parse", "HEAD"])?)?;
        let blob = oid(private_git(&["rev-parse", "HEAD:file"])?)?;
        host_git(&["update-ref", "refs/heads/lane", &base.to_string()])?;
        Ok(Self {
            _temp: temp,
            root,
            home,
            state,
            git: executable,
            project,
            lane,
            source,
            worktree,
            import_attempt: AttemptId::from_bytes([0; 16]),
            base,
            head,
            base_blob,
            blob,
        })
    }

    fn common_objects(&self) -> PathBuf {
        self.project.join(".git/objects")
    }

    fn overlay(&mut self) -> TestResult<(Directory, PathBuf)> {
        // The original fixture wrote a private object tip to the shared ref.
        // Restore the shared base before preparing the production ref overlay.
        fs::write(
            self.project.join(".git/refs/heads/lane"),
            format!("{}\n", self.base),
        )?;
        git(
            &self.git,
            &self.home,
            &self.lane,
            None,
            &["read-tree", &self.base.to_string()],
        )?;
        let (attempt, temporary) = crate::tests::scratch_layout(&self.state, self.import_attempt)?;
        let scratch = temporary.join("candidate-0");
        fs::create_dir_all(&scratch)?;
        let private_objects = scratch.join("git-objects");
        fs::rename(&self.source, &private_objects)?;
        self.source = private_objects;
        super::prepare_refs(
            &self.git,
            self.worktree.repo(),
            &Directory::open_anchor(&scratch)?,
            "refs/heads/lane",
            self.base,
        )?;
        let attempt = Directory::open_anchor(&attempt)?;
        super::bind(&attempt, &scratch)?;
        let source = super::bound_source(&attempt)?.ok_or("bound overlay")?;
        assert_eq!(super::private_tip(&source, "refs/heads/lane")?, self.base);
        fs::write(
            scratch.join("git-common/refs/heads/lane"),
            format!("{}\n", self.head),
        )?;
        self.git_overlay(&scratch, &["read-tree", &self.head.to_string()])?;
        Ok((attempt, scratch))
    }

    fn git_overlay(&self, scratch: &Path, args: &[&str]) -> TestResult<Output> {
        let output = self.git_overlay_raw(scratch, args)?;
        if !output.status.success() {
            return Err(format!(
                "overlay Git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(output)
    }

    fn git_overlay_raw(&self, scratch: &Path, args: &[&str]) -> TestResult<Output> {
        let output = provenant_os::fixture::git_command_at(&self.git)
            .env_clear()
            .envs(provenant_os::fixture::fixture_git_settings())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_DIR", scratch.join("git-common"))
            .env("GIT_COMMON_DIR", scratch.join("git-common"))
            .env("GIT_WORK_TREE", &self.lane)
            .env("GIT_OBJECT_DIRECTORY", &self.source)
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(args)
            .current_dir(&self.lane)
            .output()?;
        // This helper deliberately selects the common dir directly to pin the
        // private merge state there. Keep the linked registration's per-worktree
        // HEAD in step: the production shim writes HEAD through the registration,
        // and a stale symbolic ref makes Git refuse to check out that branch as
        // "already used by" the lane worktree.
        let common = scratch.join("git-common");
        let registration_head = common
            .join(provenant_core::LANE_GIT_WORKTREES_DIR)
            .join(provenant_core::LANE_GIT_REGISTRATION)
            .join("HEAD");
        if registration_head.is_file() {
            fs::copy(common.join("HEAD"), registration_head)?;
        }
        Ok(output)
    }

    fn prepare_attempt(&self, id: AttemptId, base: GitOid) -> TestResult<(Directory, PathBuf)> {
        let (attempt_path, temporary) = crate::tests::scratch_layout(&self.state, id)?;
        let scratch = temporary.join("candidate-0");
        fs::create_dir_all(&scratch)?;
        let attempt = Directory::open_anchor(&attempt_path)?;
        super::prepare_bound(
            &self.git,
            self.worktree.repo(),
            &attempt,
            &scratch,
            "refs/heads/lane",
            base,
        )?;
        Ok((attempt, scratch))
    }

    fn git_attempt(&self, scratch: &Path, args: &[&str]) -> TestResult<Output> {
        let common = scratch.join("git-common");
        let mut command = provenant_os::fixture::git_command_at(&self.git);
        command
            .env_clear()
            .envs(provenant_os::fixture::fixture_git_settings())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", scratch.join("gitconfig"))
            .env("GIT_DIR", &common)
            .env("GIT_COMMON_DIR", &common)
            .env("GIT_INDEX_FILE", common.join("index"))
            .env("GIT_WORK_TREE", &self.lane)
            .env("GIT_OBJECT_DIRECTORY", scratch.join("git-objects"))
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(args)
            .current_dir(&self.lane);
        let output = command.output()?;
        if !output.status.success() {
            return Err(format!(
                "attempt Git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(output)
    }

    // A private commit leaves a cache-tree in the linked worktree index whose
    // objects live only in `source`. Host GC reads every worktree index, so
    // restore this finished fixture's index to a tree the host actually owns.
    fn collect_shared_objects(&self) -> TestResult {
        git(
            &self.git,
            &self.home,
            &self.lane,
            None,
            &["read-tree", &self.base.to_string()],
        )?;
        git(
            &self.git,
            &self.home,
            &self.project,
            None,
            &["reflog", "expire", "--expire=now", "--all"],
        )?;
        git(
            &self.git,
            &self.home,
            &self.project,
            None,
            &["gc", "--prune=now"],
        )?;
        Ok(())
    }

    fn import(&self) -> crate::Result<()> {
        super::settle(
            &self.git,
            self.worktree.repo(),
            Some(&Directory::open_anchor(&self.source)?),
            self.head,
        )
    }

    fn pack(&self) -> TestResult<PathBuf> {
        fs::write(
            self.project.join(".git/refs/heads/lane"),
            format!("{}\n", self.head),
        )?;
        git(
            &self.git,
            &self.home,
            &self.lane,
            Some(&self.source),
            &["repack", "-ad"],
        )?;
        fs::write(
            self.project.join(".git/refs/heads/lane"),
            format!("{}\n", self.base),
        )?;
        let packs = fs::read_dir(self.source.join("pack"))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        packs
            .into_iter()
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .ok_or_else(|| "private repack produced no pack".into())
    }

    fn assert_not_published(&self) {
        assert!(!object_path(&self.common_objects(), self.head).exists());
        assert!(!object_path(&self.common_objects(), self.blob).exists());
        assert!(
            fs::read_dir(self.common_objects().join("pack"))
                .is_ok_and(|mut entries| entries.next().is_none()),
            "unverified pack was published"
        );
    }
}

#[test]
fn host_prepared_private_repository_reads_shared_base_and_imports_new_commit() -> TestResult {
    for format in ["sha1", "sha256"] {
        let mut fixture = Fixture::new(format)?;
        let (attempt_path, temporary) =
            crate::tests::scratch_layout(&fixture.state, AttemptId::from_bytes([11; 16]))?;
        let scratch = temporary.join("candidate-0");
        fs::create_dir_all(&scratch)?;
        let attempt = Directory::open_anchor(&attempt_path)?;
        super::prepare_bound(
            &fixture.git,
            fixture.worktree.repo(),
            &attempt,
            &scratch,
            "refs/heads/lane",
            fixture.base,
        )?;
        fixture.source = scratch.join("git-objects");
        fixture.git_overlay(&scratch, &["cat-file", "-e", &fixture.base.to_string()])?;
        fs::write(fixture.lane.join("file"), "host-prepared private commit\n")?;
        fixture.git_overlay(&scratch, &["add", "file"])?;
        fixture.git_overlay(&scratch, &["commit", "-qm", "host-prepared private commit"])?;
        let source = super::bound_source(&attempt)?.ok_or("bound private Git")?;
        let head = super::private_tip(&source, "refs/heads/lane")?;
        assert_ne!(head, fixture.base);
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
            fixture.base
        );
        super::settle(
            &fixture.git,
            fixture.worktree.repo(),
            Some(&source.objects),
            head,
        )?;
        publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: fixture.base,
                launch_ref: None,
                head,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
        )?;
        let content = git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["show", "lane:file"],
        )?;
        assert_eq!(content.stdout, b"host-prepared private commit\n");
    }
    Ok(())
}

#[test]
// Spec: docs/specs/run-launch.md#admission-and-custody
fn shared_object_snapshot_bounds_empty_files_and_directories() -> TestResult {
    let source = tempfile::tempdir()?;
    fs::write(source.path().join("first"), b"")?;
    fs::write(source.path().join("second"), b"")?;
    fs::create_dir(source.path().join("empty"))?;
    let source = Directory::open_anchor(source.path())?;
    assert!(matches!(
        super::object_bytes_with_entries(&source, 0, &mut 2),
        Err(crate::RunError::ObjectImportLimit(_))
    ));
    assert_eq!(super::object_bytes_with_entries(&source, 0, &mut 3)?, 0);
    let refused = tempfile::tempdir()?;
    let refused = Directory::open_anchor(refused.path())?;
    assert!(matches!(
        super::snapshot_source(&source, &refused, &mut 0, &mut 2, 0),
        Err(crate::RunError::ObjectImportLimit(_))
    ));
    let copied = tempfile::tempdir()?;
    let copied = Directory::open_anchor(copied.path())?;
    super::snapshot_source(&source, &copied, &mut 0, &mut 3, 0)?;
    assert_eq!(copied.open_read(OsStr::new("first"))?.metadata()?.size, 0);
    assert_eq!(copied.open_read(OsStr::new("second"))?.metadata()?.size, 0);
    copied.open_verified_directory(OsStr::new("empty"))?;
    Ok(())
}

#[test]
// Spec: docs/specs/run-launch.md#admission-and-custody
fn per_attempt_git_views_keep_identity_and_configuration_private() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let (_, first) = fixture.prepare_attempt(AttemptId::from_bytes([1; 16]), fixture.base)?;
    let (_, second) = fixture.prepare_attempt(AttemptId::from_bytes([2; 16]), fixture.base)?;
    let first_common = first.join("git-common");
    let second_common = second.join("git-common");
    assert_ne!(first_common, second_common);
    assert_ne!(first_common.join("index"), second_common.join("index"));
    assert_ne!(
        first_common.join("refs/heads/lane"),
        second_common.join("refs/heads/lane")
    );

    fs::write(
        first.join("gitconfig"),
        b"[credential]\n\thelper = fixture-attempt-one\n[user]\n\tname = Attempt One\n",
    )?;
    fs::write(
        second.join("gitconfig"),
        b"[credential]\n\thelper = fixture-attempt-two\n[user]\n\tname = Attempt Two\n",
    )?;
    assert_eq!(
        fixture
            .git_attempt(
                &first,
                &["config", "--global", "--get", "credential.helper"]
            )?
            .stdout,
        b"fixture-attempt-one\n"
    );
    assert_eq!(
        fixture
            .git_attempt(
                &second,
                &["config", "--global", "--get", "credential.helper"]
            )?
            .stdout,
        b"fixture-attempt-two\n"
    );
    assert_eq!(
        fixture
            .git_attempt(&first, &["config", "--global", "--get", "user.name"])?
            .stdout,
        b"Attempt One\n"
    );
    assert_eq!(
        fixture
            .git_attempt(&second, &["config", "--global", "--get", "user.name"])?
            .stdout,
        b"Attempt Two\n"
    );

    fs::write(
        first_common.join("config"),
        b"[credential]\n\thelper = private-one\n",
    )?;
    let second_config = fs::read(second_common.join("config"))?;
    assert_eq!(fs::read(second_common.join("config"))?, second_config);
    assert_eq!(
        fs::read(first_common.join("config"))?,
        b"[credential]\n\thelper = private-one\n"
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-launch.md#admission-and-custody
fn plain_commit_excludes_a_sibling_attempts_staged_path() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let (_, lane_scratch) =
        fixture.prepare_attempt(AttemptId::from_bytes([3; 16]), fixture.base)?;
    let (_, sibling_scratch) =
        fixture.prepare_attempt(AttemptId::from_bytes([4; 16]), fixture.base)?;

    fs::write(
        fixture.lane.join("sibling-staged"),
        "sibling staged bytes\n",
    )?;
    fixture.git_attempt(&sibling_scratch, &["add", "sibling-staged"])?;
    let sibling_index = fs::read(sibling_scratch.join("git-common/index"))?;

    fs::write(fixture.lane.join("lane-owned"), "lane owned bytes\n")?;
    fixture.git_attempt(&lane_scratch, &["add", "lane-owned"])?;
    // No pathspec: the index itself must define the lane's commit boundary.
    fixture.git_attempt(&lane_scratch, &["commit", "-qm", "lane commit"])?;
    let lane_head = oid(fixture.git_attempt(&lane_scratch, &["rev-parse", "HEAD"])?)?;
    let changed = fixture.git_attempt(
        &lane_scratch,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            &lane_head.to_string(),
        ],
    )?;
    assert_eq!(changed.stdout, b"lane-owned\n");
    assert_eq!(
        fixture
            .git_attempt(&sibling_scratch, &["show", ":sibling-staged"])?
            .stdout,
        b"sibling staged bytes\n"
    );
    assert_eq!(
        fs::read(sibling_scratch.join("git-common/index"))?,
        sibling_index
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-launch.md#admission-and-custody
fn launch_at_an_advanced_tip_preserves_a_live_siblings_staged_index() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let (_, sibling_scratch) =
        fixture.prepare_attempt(AttemptId::from_bytes([5; 16]), fixture.base)?;
    fs::write(fixture.lane.join("sibling-staged"), "live staged bytes\n")?;
    fixture.git_attempt(&sibling_scratch, &["add", "sibling-staged"])?;
    let sibling_index = fs::read(sibling_scratch.join("git-common/index"))?;

    let advanced = child_of(&fixture, fixture.base, "branch advanced")?;
    update_ref(&fixture, "refs/heads/lane", advanced)?;
    let (launched, launched_scratch) =
        fixture.prepare_attempt(AttemptId::from_bytes([6; 16]), advanced)?;
    let source = super::bound_source(&launched)?.ok_or("launched private view")?;
    assert_eq!(super::private_tip(&source, "refs/heads/lane")?, advanced);
    assert_eq!(
        oid(fixture.git_attempt(&launched_scratch, &["write-tree"])?)?,
        oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["rev-parse", &format!("{advanced}^{{tree}}")]
        )?)?
    );
    assert_eq!(
        fs::read(sibling_scratch.join("git-common/index"))?,
        sibling_index
    );
    assert_eq!(
        fixture
            .git_attempt(&sibling_scratch, &["show", ":sibling-staged"])?
            .stdout,
        b"live staged bytes\n"
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-launch.md#admission-and-custody
fn private_commits_survive_a_losing_host_settlement_cas() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let (first_attempt, first_scratch) =
        fixture.prepare_attempt(AttemptId::from_bytes([7; 16]), fixture.base)?;
    let (second_attempt, second_scratch) =
        fixture.prepare_attempt(AttemptId::from_bytes([8; 16]), fixture.base)?;

    fs::write(fixture.lane.join("first-writer-file"), "first commit\n")?;
    fixture.git_attempt(&first_scratch, &["add", "first-writer-file"])?;
    fixture.git_attempt(&first_scratch, &["commit", "-qm", "first writer"])?;
    let first_source = super::bound_source(&first_attempt)?.ok_or("first private source")?;
    let first_head = super::private_tip(&first_source, "refs/heads/lane")?;

    fs::write(fixture.lane.join("second-writer-file"), "second commit\n")?;
    fixture.git_attempt(&second_scratch, &["add", "second-writer-file"])?;
    fixture.git_attempt(&second_scratch, &["commit", "-qm", "second writer"])?;
    let second_source = super::bound_source(&second_attempt)?.ok_or("second private source")?;
    let second_head = super::private_tip(&second_source, "refs/heads/lane")?;
    assert_ne!(first_head, second_head);

    super::settle(
        &fixture.git,
        fixture.worktree.repo(),
        Some(&first_source.objects),
        first_head,
    )?;
    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: first_head,
            attempt: AttemptId::from_bytes([1; 16]),
            history: LaneHistory::default(),
        },
    )?;
    super::settle(
        &fixture.git,
        fixture.worktree.repo(),
        Some(&second_source.objects),
        second_head,
    )?;
    // The host branch moved after the second writer prepared at the same base,
    // so its settlement CAS loses. The default rebase setting publishes the
    // sibling histories as a host merge: both private commits stay reachable.
    let published = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: second_head,
            attempt: AttemptId::from_bytes([2; 16]),
            history: LaneHistory::default(),
        },
    )?;
    assert_eq!(published.previous, first_head);
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        published.tip
    );
    let parents = git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "rev-list",
            "--parents",
            "-n",
            "1",
            &published.tip.to_string(),
        ],
    )?;
    let parents = String::from_utf8_lossy(&parents.stdout);
    assert!(parents.contains(&first_head.to_string()), "{parents}");
    assert!(parents.contains(&second_head.to_string()), "{parents}");
    assert_eq!(
        super::private_tip(&second_source, "refs/heads/lane")?,
        second_head
    );
    assert_eq!(
        fixture
            .git_attempt(
                &second_scratch,
                &["show", &format!("{second_head}:second-writer-file")]
            )?
            .stdout,
        b"second commit\n"
    );
    Ok(())
}

#[test]
fn private_loose_objects_are_verified_and_imported_for_both_hash_formats() -> TestResult {
    for format in ["sha1", "sha256"] {
        let fixture = Fixture::new(format)?;
        fixture.assert_not_published();
        fixture.import()?;
        let output = git(
            &fixture.git,
            &fixture.home,
            &fixture.lane,
            None,
            &["show", &format!("{}:file", fixture.head)],
        )?;
        assert_eq!(output.stdout, b"private lane blob\n");
        verify_graph(
            &fixture.git,
            fixture.worktree.repo().common_git_dir(),
            &fixture.lane,
            fixture.head,
        )?;
    }
    Ok(())
}

#[test]
fn private_loose_blob_and_commit_hash_mismatches_refuse_before_publication() -> TestResult {
    for format in ["sha1", "sha256"] {
        for corrupt_commit in [false, true] {
            let fixture = Fixture::new(format)?;
            let (target, donor) = if corrupt_commit {
                (fixture.head, fixture.base)
            } else {
                (fixture.blob, fixture.base_blob)
            };
            // A lane shell can replace its own loose objects. A valid zlib
            // object under the wrong digest must still fail host receipt.
            let target_path = object_path(&fixture.source, target);
            let donor_path = object_path(&fixture.project.join(".git/objects"), donor);
            let output = Command::new("/bin/sh")
                .args([
                    "-c",
                    "chmod u+w \"$2\" && cp \"$1\" \"$2\"",
                    "corrupt-object",
                ])
                .arg(&donor_path)
                .arg(&target_path)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(fs::read(&target_path)?, fs::read(&donor_path)?);
            assert!(
                fixture.import().is_err(),
                "format={format}, corrupt_commit={corrupt_commit}"
            );
            fixture.assert_not_published();
        }
    }
    Ok(())
}

#[test]
fn corrupt_private_pack_cannot_contaminate_shared_objects() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let pack = fixture.pack()?;
    let mut bytes = fs::read(&pack)?;
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o600))?;
    fs::write(pack, bytes)?;
    match fixture.import() {
        Err(_) => fixture.assert_not_published(),
        Ok(()) => {
            git(
                &fixture.git,
                &fixture.home,
                &fixture.project,
                None,
                &["fsck", "--full"],
            )?;
            assert_eq!(
                git(
                    &fixture.git,
                    &fixture.home,
                    &fixture.project,
                    None,
                    &["show", &format!("{}:file", fixture.head)]
                )?
                .stdout,
                b"private lane blob\n"
            );
        }
    }
    Ok(())
}

#[test]
fn missing_reachable_private_object_refuses_before_publication() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    fs::remove_file(object_path(&fixture.source, fixture.blob))?;
    assert!(fixture.import().is_err());
    fixture.assert_not_published();
    Ok(())
}

#[test]
fn private_ref_overlay_keeps_host_and_sibling_fetch_usable_until_verified_publication() -> TestResult
{
    let mut fixture = Fixture::new("sha1")?;
    let (attempt, scratch) = fixture.overlay()?;
    fixture.git_overlay(
        &scratch,
        &["commit", "--allow-empty", "-qm", "private overlay commit"],
    )?;
    fixture.head = oid(fixture.git_overlay(&scratch, &["rev-parse", "HEAD"])?)?;
    let source = super::bound_source(&attempt)?.ok_or("bound overlay")?;
    assert_eq!(
        super::private_tip(&source, "refs/heads/lane")?,
        fixture.head
    );
    let shared_tip = || -> TestResult<GitOid> {
        oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["rev-parse", "refs/heads/lane"],
        )?)
    };
    assert_eq!(shared_tip()?, fixture.base);
    fixture.assert_not_published();

    let remote = fixture.root.join("remote");
    fs::create_dir(&remote)?;
    git(
        &fixture.git,
        &fixture.home,
        &remote,
        None,
        &["init", "-q", "-b", "main"],
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &remote,
        None,
        &["commit", "--allow-empty", "-qm", "remote advancement"],
    )?;
    let sibling = fixture.root.join("sibling");
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "worktree",
            "add",
            "-qb",
            "sibling",
            sibling.to_str().ok_or("sibling path")?,
            "main",
        ],
    )?;
    for cwd in [&fixture.project, &sibling] {
        git(
            &fixture.git,
            &fixture.home,
            cwd,
            None,
            &[
                "-c",
                "protocol.file.allow=always",
                "fetch",
                "--no-tags",
                "--refmap=",
                remote.to_str().ok_or("remote path")?,
                "main",
            ],
        )?;
    }
    assert_eq!(shared_tip()?, fixture.base);
    fixture.import()?;
    assert_eq!(shared_tip()?, fixture.base);
    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: fixture.head,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?;
    assert_eq!(shared_tip()?, fixture.head);
    Ok(())
}

#[test]
fn private_tip_ignores_lane_configuration_and_refuses_symlinked_refs() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (attempt, scratch) = fixture.overlay()?;
    let marker = fixture.root.join("host-callback-executed");
    fs::write(
        scratch.join("git-common/config"),
        format!(
            "[core]\nfsmonitor = \"/bin/sh -c 'touch {}'\"\n[invalid configuration\n",
            marker.display()
        ),
    )?;
    let source = super::bound_source(&attempt)?.ok_or("bound overlay")?;
    assert_eq!(
        super::private_tip(&source, "refs/heads/lane")?,
        fixture.head
    );
    fixture.import()?;
    assert!(!marker.exists());
    let private_ref = scratch.join("git-common/refs/heads/lane");
    fs::remove_file(&private_ref)?;
    symlink(fixture.project.join(".git/refs/heads/lane"), private_ref)?;
    assert!(super::private_tip(&source, "refs/heads/lane").is_err());
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn private_tip_resolves_a_packed_selected_ref_and_rejects_ambiguous_records() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (attempt, scratch) = fixture.overlay()?;
    fs::remove_file(scratch.join("git-common/refs/heads/lane"))?;
    let packed = scratch.join("git-common/packed-refs");
    let entry = format!("{} refs/heads/lane\n", fixture.head);
    fs::write(&packed, format!("# pack-refs with: sorted\n{entry}"))?;
    let source = super::bound_source(&attempt)?.ok_or("bound overlay")?;
    assert_eq!(
        super::private_tip(&source, "refs/heads/lane")?,
        fixture.head
    );
    fs::write(&packed, format!("{entry}{entry}"))?;
    assert!(super::private_tip(&source, "refs/heads/lane").is_err());
    fs::remove_file(&packed)?;
    let external = fixture.root.join("external-packed-refs");
    fs::write(&external, entry)?;
    symlink(external, packed)?;
    assert!(super::private_tip(&source, "refs/heads/lane").is_err());
    Ok(())
}

#[test]
fn shared_branch_publication_compares_base_merges_divergence_and_is_idempotent() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    fixture.overlay()?;
    fixture.import()?;
    for _ in 0..2 {
        publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: fixture.base,
                launch_ref: None,
                head: fixture.head,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
        )?;
    }
    let published = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", "refs/heads/lane"],
    )?)?;
    assert_eq!(published, fixture.head);

    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let divergent = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "commit-tree",
            &tree.to_string(),
            "-p",
            &fixture.base.to_string(),
            "-m",
            "competing host branch update",
        ],
    )?)?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "update-ref",
            "refs/heads/lane",
            &divergent.to_string(),
            &fixture.head.to_string(),
        ],
    )?;
    let published = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: fixture.head,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?;
    assert_ne!(published.tip, divergent);
    let parents = git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "rev-list",
            "--parents",
            "-n",
            "1",
            &published.tip.to_string(),
        ],
    )?;
    let parents = String::from_utf8_lossy(&parents.stdout);
    assert!(parents.contains(&fixture.head.to_string()), "{parents}");
    assert!(parents.contains(&divergent.to_string()), "{parents}");
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        published.tip
    );

    // A lane may still configure the old retain-and-refuse outcome. It is a
    // configured stop for its own branch, typed and final for settlement.
    update_ref(&fixture, "refs/heads/lane", divergent)?;
    let refuse = LaneHistory {
        rebase: provenant_config::Setting {
            value: provenant_config::Rebase::Refuse,
            source: provenant_records::Layer::Project,
        },
        ..LaneHistory::default()
    };
    let refusal = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: fixture.head,
            attempt: fixture.import_attempt,
            history: refuse,
        },
    )
    .expect_err("a forked lane history is refused when configured so");
    // Typed and final: settlement retains the private history at once instead
    // of retrying a refusal no retry can change.
    assert!(matches!(
        refusal,
        crate::RunError::PublicationDiverged { ref setting }
            if setting.contains("lanes.history.rebase = refuse")
                && setting.contains("source: project")
    ));
    assert!(refusal.import_refusal_is_final() && refusal.is_publication_refusal());
    let actual = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", "refs/heads/lane"],
    )?)?;
    assert_eq!(actual, divergent);
    Ok(())
}

#[test]
fn a_divergent_publication_that_conflicts_names_the_files_and_retains_the_branch() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let commit_with = |contents: &str, message: &str| -> TestResult<GitOid> {
        fs::write(fixture.project.join("conflict.txt"), contents)?;
        git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["add", "conflict.txt"],
        )?;
        let tree = oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["write-tree"],
        )?)?;
        oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &[
                "commit-tree",
                &tree.to_string(),
                "-p",
                &fixture.base.to_string(),
                "-m",
                message,
            ],
        )?)
    };
    let host = commit_with("host side\n", "host update")?;
    let lane = commit_with("lane side\n", "lane update")?;
    update_ref(&fixture, "refs/heads/lane", host)?;
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: lane,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )
    .expect_err("a real conflict stays retained");
    assert!(matches!(
        error,
        crate::RunError::PublicationConflict {
            ref conflicting_files,
            ref setting,
        } if conflicting_files
            .iter()
            .any(|file| file.as_str() == "conflict.txt")
            && setting.contains("lanes.history.rebase = allow")
    ));
    assert!(error.import_refusal_is_final() && error.is_publication_refusal());
    let message = error.to_string();
    assert!(message.contains("conflict.txt"), "{message}");
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        host
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#settlement
fn the_unrooted_decision_judges_the_lane_head_before_any_host_merge() -> TestResult {
    use provenant_config::{HistoryEffect, Setting};
    use provenant_records::Layer;
    let fixture = Fixture::new("sha1")?;
    // The host branch was rewritten onto a root the lane never saw, so a merge
    // of it would descend the branch while the lane head descends neither it
    // nor the launch base.
    let root = commit_of(
        &fixture,
        tree_with(&fixture, &[("root.txt", "unrelated root\n")])?,
        None,
        "unrelated root",
    )?;
    let host = commit_of(
        &fixture,
        tree_with(&fixture, &[("host.txt", "host side\n")])?,
        Some(root),
        "host rewrite",
    )?;
    let lane = commit_of(
        &fixture,
        tree_with(&fixture, &[("lane.txt", "lane side\n")])?,
        Some(root),
        "lane commit",
    )?;
    update_ref(&fixture, "refs/heads/lane", host)?;
    let history = LaneHistory {
        unrooted_tip: Setting {
            value: HistoryEffect::Refuse,
            source: Layer::Host,
        },
        ..LaneHistory::default()
    };
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: lane,
            attempt: fixture.import_attempt,
            history,
        },
    )
    .expect_err("the lane head descends none of the known history");
    assert!(matches!(
        error,
        crate::RunError::LaneTipUnrooted(ref cause)
            if cause.tip == lane && cause.base == fixture.base
    ));
    // The merge never ran: the branch stays where the host left it.
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        host
    );
    Ok(())
}

#[test]
fn a_lane_tip_that_shares_no_history_with_the_host_branch_is_refused_as_unrelated() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    // The host branch is an unrelated root; the lane descends only its launch
    // base. Git refuses this merge, and the refusal is typed, not a crash.
    let host = commit_of(
        &fixture,
        tree_with(&fixture, &[("host.txt", "host side\n")])?,
        None,
        "unrelated host tip",
    )?;
    let lane = child_of(&fixture, fixture.base, "lane commit")?;
    update_ref(&fixture, "refs/heads/lane", host)?;
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: lane,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )
    .expect_err("unrelated histories cannot be merged");
    assert!(matches!(
        error,
        crate::RunError::PublicationUnrelated { ref setting }
            if setting.contains("lanes.history.rebase = allow")
    ));
    assert!(error.import_refusal_is_final() && error.is_publication_refusal());
    let message = error.to_string();
    assert!(message.contains("invent a common ancestor"), "{message}");
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        host
    );
    Ok(())
}

#[test]
fn a_configured_merge_driver_no_path_names_does_not_block_a_clean_divergence() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let marker = recording_driver(&fixture, "recorder")?;
    let (ancestor, lane) = divergence(&fixture, None)?;
    let host = lane_branch(&fixture)?;
    let published = publish_diverged(&fixture, ancestor, lane)?;
    assert!(published.merged);
    assert_ne!(published.tip, host);
    let shared = git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["show", &format!("{}:shared", published.tip)],
    )?;
    assert_eq!(
        String::from_utf8(shared.stdout)?,
        "H\n2\n3\n4\n5\n6\nL\n",
        "both sides' edits survive the merge"
    );
    assert_eq!(lane_branch(&fixture)?, published.tip);
    assert!(!marker.exists(), "a driver no path names never runs");
    Ok(())
}

/// Every way Git can be told that a path uses the configured merge driver
/// `recorder`. A vector is in this list because Git reads it in a host merge:
/// the same divergence merges cleanly when no vector names the driver.
#[derive(Clone, Copy, Debug)]
enum DriverVector {
    /// `.gitattributes` committed on every side and staged in the checkout.
    Tracked,
    /// `.gitattributes` in the host checkout only.
    Checkout,
    /// `$GIT_DIR/info/attributes`.
    InfoAttributes,
    /// A file named by `core.attributesFile`.
    AttributesFile,
    /// No attribute at all: `merge.default` names the driver for every path.
    MergeDefault,
}

const DRIVER_VECTORS: [DriverVector; 5] = [
    DriverVector::Tracked,
    DriverVector::Checkout,
    DriverVector::InfoAttributes,
    DriverVector::AttributesFile,
    DriverVector::MergeDefault,
];

const NAMES_DRIVER: &str = "shared merge=recorder\n";

impl DriverVector {
    fn committed_attributes(self) -> Option<&'static str> {
        matches!(self, Self::Tracked).then_some(NAMES_DRIVER)
    }

    fn wire(self, fixture: &Fixture) -> TestResult {
        match self {
            Self::Tracked => {}
            Self::Checkout => fs::write(fixture.project.join(".gitattributes"), NAMES_DRIVER)?,
            Self::InfoAttributes => {
                fs::create_dir_all(fixture.project.join(".git/info"))?;
                fs::write(fixture.project.join(".git/info/attributes"), NAMES_DRIVER)?;
            }
            Self::AttributesFile => {
                let file = fixture.root.join("attributes-file");
                fs::write(&file, NAMES_DRIVER)?;
                set_config(
                    fixture,
                    "core.attributesFile",
                    file.to_str().ok_or("attributes path is not UTF-8")?,
                )?;
            }
            Self::MergeDefault => set_config(fixture, "merge.default", "recorder")?,
        }
        Ok(())
    }
}

#[test]
fn no_configured_merge_driver_runs_in_the_host_merge_however_it_is_named() -> TestResult {
    for vector in DRIVER_VECTORS {
        let fixture = Fixture::new("sha1")?;
        let marker = recording_driver(&fixture, "recorder")?;
        let (ancestor, lane) = divergence(&fixture, vector.committed_attributes())?;
        vector.wire(&fixture)?;
        let live =
            assert_driver_never_runs(&fixture, &marker, ancestor, lane, &format!("{vector:?}"))?;
        // Every Git reads these three, so none may pass by being ignored.
        if matches!(
            vector,
            DriverVector::InfoAttributes
                | DriverVector::AttributesFile
                | DriverVector::MergeDefault
        ) {
            assert!(live, "{vector:?} must reach the driver in a plain merge");
        }
    }
    Ok(())
}

/// Names a driver key can hold that a naive split or length check mishandles:
/// `=` in the name, and the empty name (`[merge ""]`, selected by `merge=`).
#[test]
fn an_unusually_named_driver_is_replaced_exactly() -> TestResult {
    for name in ["odd=name", ""] {
        let fixture = Fixture::new("sha1")?;
        let marker = recording_driver(&fixture, name)?;
        let (ancestor, lane) = divergence(&fixture, None)?;
        fs::create_dir_all(fixture.project.join(".git/info"))?;
        fs::write(
            fixture.project.join(".git/info/attributes"),
            format!("shared merge={name}\n"),
        )?;
        let label = format!("driver name {name:?}");
        let live = assert_driver_never_runs(&fixture, &marker, ancestor, lane, &label)?;
        assert!(live, "{label} must be reachable in a plain merge");
    }
    Ok(())
}

#[test]
fn renormalization_cannot_run_a_configured_filter_in_the_host_merge() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let (script, marker) = recording_script(&fixture, "filter")?;
    set_config(
        &fixture,
        "filter.recorder.clean",
        script.to_str().ok_or("filter path is not UTF-8")?,
    )?;
    set_config(&fixture, "merge.renormalize", "true")?;
    let (ancestor, lane) = divergence(&fixture, None)?;
    fs::create_dir_all(fixture.project.join(".git/info"))?;
    fs::write(
        fixture.project.join(".git/info/attributes"),
        "shared filter=recorder\n",
    )?;
    // Git alone, merging this pair, applies the filter; the host merge must not.
    plain_merge_runs_the_driver(&fixture, &marker, lane)?;
    let published = publish_diverged(&fixture, ancestor, lane)?;
    assert!(published.merged, "the divergence is clean without a filter");
    assert!(!marker.exists(), "no filter ran during the host merge");
    Ok(())
}

#[test]
fn a_real_conflict_is_unchanged_by_a_configured_merge_driver() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let marker = recording_driver(&fixture, "recorder")?;
    // Both sides edit the same line, so the text merge conflicts with or
    // without a driver, and the lane's commits stay where they were.
    let (ancestor, _) = divergence(&fixture, None)?;
    let conflicting = {
        let tree = tree_with(&fixture, &[("shared", "L\n2\n3\n4\n5\n6\n7\n")])?;
        commit_of(&fixture, tree, Some(ancestor), "lane edits the host's line")?
    };
    let error = publish_diverged(&fixture, ancestor, conflicting)
        .expect_err("the same line conflicts with or without a driver");
    assert!(
        matches!(
            error,
            crate::RunError::PublicationConflict { ref conflicting_files, .. }
                if conflicting_files.iter().map(String::as_str).eq(["shared"])
        ),
        "{error}"
    );
    assert!(!marker.exists(), "a driver no path names never runs");
    Ok(())
}

#[test]
fn a_branch_rewound_behind_its_launch_base_is_refused_not_fast_forwarded() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    // The lane launched from `launch`, and the branch has since been rewound to
    // its parent. Publishing would reinstate the history the host removed.
    let launch = child_of(&fixture, fixture.base, "launch base")?;
    update_ref(&fixture, "refs/heads/lane", fixture.base)?;
    let head = child_of(&fixture, launch, "lane commit")?;
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: launch,
            launch_ref: None,
            head,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )
    .expect_err("a branch behind its launch base is not fast-forwarded");
    assert!(matches!(
        error,
        crate::RunError::PublicationRewound { branch_tip, base }
            if branch_tip == fixture.base && base == launch
    ));
    assert!(error.import_refusal_is_final() && error.is_publication_refusal());
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        fixture.base
    );
    Ok(())
}

#[test]
fn a_head_the_branch_already_contains_never_advances_to_a_tip_someone_else_reached() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _scratch) = fixture.overlay()?;
    fixture.import()?;
    // Publish the lane head, then let the host advance the branch past it, so
    // the next publication finds the head already contained and changes nothing.
    publish_tip(&fixture, fixture.head, fixture.import_attempt)?;
    let ahead = child_of(&fixture, fixture.head, "host advance")?;
    update_ref(&fixture, "refs/heads/lane", ahead)?;
    let published = publish_tip(&fixture, fixture.head, fixture.import_attempt)?;
    assert_eq!(published.previous, ahead);
    assert_eq!(published.tip, ahead);
    assert!(!published.merged);
    assert!(
        !published.ends_at_head(fixture.head, None),
        "a contained head must not move this worktree to a tip someone else advanced"
    );
    assert!(published.ends_at_head(ahead, None));
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        ahead
    );
    Ok(())
}

#[test]
fn a_resume_after_a_host_merge_converges_on_the_merge_itself() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _scratch) = fixture.overlay()?;
    fixture.import()?;
    let mut recorded = None;
    // Publish the imported head first, then move the host branch onto a
    // competing commit off the launch base so the next publication merges it.
    publish_recorded(
        &fixture,
        fixture.head,
        fixture.import_attempt,
        &mut recorded,
    )?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let divergent = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "commit-tree",
            &tree.to_string(),
            "-p",
            &fixture.base.to_string(),
            "-m",
            "competing host update",
        ],
    )?)?;
    update_ref(&fixture, "refs/heads/lane", divergent)?;
    let first = publish_recorded(
        &fixture,
        fixture.head,
        fixture.import_attempt,
        &mut recorded,
    )?;
    assert!(
        first.merged,
        "the publication must merge the diverged host branch"
    );
    let merge = first.tip;
    assert_eq!(recorded, Some(merge));
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        merge
    );

    // Simulate the crash between the branch CAS and the worktree advance and
    // phase checkpoint. The resume finds the head already contained, so it
    // reports the merge as the branch tip without merging again.
    let resumed = publish_tip(&fixture, fixture.head, fixture.import_attempt)?;
    assert!(!resumed.merged);
    assert_eq!(resumed.tip, merge);
    assert_eq!(resumed.previous, merge);
    assert!(
        resumed.ends_at_head(fixture.head, recorded),
        "a resumed publication must converge the worktree on its own merge"
    );
    assert!(super::is_ancestor(
        &fixture.git,
        fixture.worktree.repo(),
        fixture.head,
        merge
    ));

    // A tip someone else later advanced past the merge stays out of reach.
    let ahead = child_of(&fixture, merge, "host advance after merge")?;
    update_ref(&fixture, "refs/heads/lane", ahead)?;
    let moved = publish_tip(&fixture, fixture.head, fixture.import_attempt)?;
    assert!(!moved.merged);
    assert_eq!(moved.tip, ahead);
    assert!(
        !moved.ends_at_head(fixture.head, recorded),
        "a tip someone else advanced must not move this worktree"
    );
    Ok(())
}

/// A foreign two-parent tip is not this attempt's merge in either parent order:
/// recording only the OID this attempt planned keeps a manual `git merge` of
/// the verified head, or a merge the host made from it, out of reach. The test
/// also checks the pin a crash would leave behind, since the writer clears
/// import pins only when this gate accepts the tip.
#[test]
fn foreign_two_parent_tips_never_advance_or_clear_pins() -> TestResult {
    for head_first in [true, false] {
        let mut fixture = Fixture::new("sha1")?;
        let (_attempt, _scratch) = fixture.overlay()?;
        fixture.import()?;
        let mut recorded = None;
        publish_recorded(
            &fixture,
            fixture.head,
            fixture.import_attempt,
            &mut recorded,
        )?;
        assert_eq!(recorded, Some(fixture.head));
        // Another writer's commit, unrelated to the lane head, and a manual
        // two-parent merge with the head in either parent position.
        let other = child_of(&fixture, fixture.base, "sibling history")?;
        let tree = oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["rev-parse", &format!("{}^{{tree}}", fixture.head)],
        )?)?;
        let parents = if head_first {
            [fixture.head, other]
        } else {
            [other, fixture.head]
        };
        let foreign = oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &[
                "commit-tree",
                &tree.to_string(),
                "-p",
                &parents[0].to_string(),
                "-p",
                &parents[1].to_string(),
                "-m",
                "someone else's merge of the verified head",
            ],
        )?)?;
        update_ref(&fixture, "refs/heads/lane", foreign)?;
        let pin = format!(
            "refs/provenant/import-extra/{}/extra",
            fixture.import_attempt
        );
        update_ref(&fixture, &pin, fixture.head)?;

        let resumed = publish_tip(&fixture, fixture.head, fixture.import_attempt)?;
        assert!(!resumed.merged);
        assert_eq!(resumed.tip, foreign);
        assert!(
            !resumed.ends_at_head(fixture.head, recorded),
            "a foreign two-parent tip must not advance the worktree (head first: {head_first})"
        );

        // Mirror the writer's gate: a refused tip leaves the crash's import
        // pins behind. Only an accepted tip reaches `clear_import_refs`.
        if resumed.ends_at_head(fixture.head, recorded) {
            super::clear_import_refs(
                &fixture.git,
                fixture.worktree.repo(),
                fixture.import_attempt,
            )?;
        }
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), &pin)?,
            fixture.head,
            "a refused tip must keep its import pins (head first: {head_first})"
        );
    }
    Ok(())
}

#[test]
fn a_rewound_branch_is_judged_before_an_unrooted_tip() -> TestResult {
    use provenant_config::{HistoryEffect, Setting};
    use provenant_records::Layer;
    let fixture = Fixture::new("sha1")?;
    // The branch was rewound to the launch base's parent while the lane tip
    // descends nothing. The rewound branch decides the publication, so the
    // unrooted setting never turns it into its own refusal.
    let launch = child_of(&fixture, fixture.base, "launch base")?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let orphan = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["commit-tree", &tree.to_string(), "-m", "orphan"],
    )?)?;
    update_ref(&fixture, "refs/heads/lane", fixture.base)?;
    let history = LaneHistory {
        unrooted_tip: Setting {
            value: HistoryEffect::Refuse,
            source: Layer::Host,
        },
        ..LaneHistory::default()
    };
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: launch,
            launch_ref: None,
            head: orphan,
            attempt: fixture.import_attempt,
            history,
        },
    )
    .expect_err("a branch behind its launch base is not fast-forwarded");
    assert!(matches!(
        error,
        crate::RunError::PublicationRewound { branch_tip, base }
            if branch_tip == fixture.base && base == launch
    ));
    // This path never checks the head's ancestry, so the message must not
    // claim it: the orphan head above gets the same refusal.
    let message = error.to_string();
    assert!(
        !message.contains("while the lane tip descends that base"),
        "the message must state only what was checked: {message}"
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        fixture.base
    );
    Ok(())
}

#[test]
fn an_unrooted_tip_warns_or_stays_quiet_and_the_host_merge_still_publishes() -> TestResult {
    use provenant_config::{HistoryEffect, Setting};
    use provenant_records::Layer;
    for value in [HistoryEffect::Off, HistoryEffect::Warn] {
        let fixture = Fixture::new("sha1")?;
        // The host branch and the lane tip share a root the lane never launched
        // from, so the tip is unrooted and the two histories still merge
        // cleanly.
        let root = commit_of(
            &fixture,
            tree_with(&fixture, &[("root.txt", "shared root\n")])?,
            None,
            "unrelated root",
        )?;
        let host = commit_of(
            &fixture,
            tree_with(&fixture, &[("host.txt", "host side\n")])?,
            Some(root),
            "host update",
        )?;
        let lane = commit_of(
            &fixture,
            tree_with(&fixture, &[("lane.txt", "lane side\n")])?,
            Some(root),
            "lane update",
        )?;
        update_ref(&fixture, "refs/heads/lane", host)?;
        let history = LaneHistory {
            unrooted_tip: Setting {
                value,
                source: Layer::Host,
            },
            ..LaneHistory::default()
        };
        let published = publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: fixture.base,
                launch_ref: None,
                head: lane,
                attempt: fixture.import_attempt,
                history,
            },
        )
        .map_err(|error| -> Box<dyn Error> { format!("{value:?}: {error}").into() })?;
        assert!(published.merged, "{value:?}");
        assert_ne!(published.tip, lane, "{value:?}");
        assert_eq!(published.previous, host, "{value:?}");
        assert!(published.ends_at_head(lane, None), "{value:?}");
        assert_eq!(published.ancestor, super::Ancestor::Unrooted, "{value:?}");
        assert!(
            super::is_ancestor(&fixture.git, fixture.worktree.repo(), lane, published.tip),
            "{value:?}"
        );
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
            published.tip
        );
        // The record the merge published agrees with the unrooted warning: the
        // host parent of the merge does not root the judged lane head.
        let reflog = git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["reflog", "show", "--format=%gs", "refs/heads/lane"],
        )?;
        let reflog = String::from_utf8_lossy(&reflog.stdout);
        assert!(reflog.contains("no known ancestor"), "{value:?}: {reflog}");
        assert!(
            !reflog.contains("descends from refs/heads/lane"),
            "{value:?}: {reflog}"
        );
    }
    Ok(())
}

#[test]
fn the_host_branch_roots_a_tip_only_when_the_tip_contains_it() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let root = commit_of(
        &fixture,
        tree_with(&fixture, &[("root.txt", "root\n")])?,
        None,
        "unrelated root",
    )?;
    let host = commit_of(
        &fixture,
        tree_with(&fixture, &[("host.txt", "host\n")])?,
        Some(root),
        "host update",
    )?;
    let head = commit_of(
        &fixture,
        tree_with(&fixture, &[("lane.txt", "lane\n")])?,
        Some(host),
        "lane commit",
    )?;
    // The launch base is unrelated and the repository has no remote default or
    // remote-tracking branch, so the host branch is the only candidate root and
    // it counts only when the caller says the tip already contains it.
    assert_eq!(
        super::known_ancestor(
            &fixture.git,
            fixture.worktree.repo(),
            fixture.base,
            None,
            head,
            "refs/heads/lane",
            None,
        )?,
        None
    );
    assert_eq!(
        super::known_ancestor(
            &fixture.git,
            fixture.worktree.repo(),
            fixture.base,
            None,
            head,
            "refs/heads/lane",
            Some(host),
        )?,
        Some(super::Ancestor::Known {
            reference: "refs/heads/lane".to_owned(),
            oid: host,
        })
    );
    Ok(())
}

#[test]
fn a_driver_configured_outside_the_repository_config_file_is_replaced_too() -> TestResult {
    // Each scope is reachable only through an included or worktree file, so a
    // listing that read the repository config alone would leave the driver live.
    for scope in ["include", "includeIf", "worktree"] {
        let fixture = Fixture::new("sha1")?;
        let (script, marker) = recording_script(&fixture, "driver")?;
        let section = format!(
            "[merge \"recorder\"]\n\tdriver = {} %O %A %B\n",
            script.display()
        );
        if scope == "worktree" {
            set_config(&fixture, "extensions.worktreeConfig", "true")?;
            fs::write(fixture.project.join(".git/config.worktree"), &section)?;
        } else {
            let included = fixture.root.join("merge-driver.cfg");
            fs::write(&included, &section)?;
            let key = if scope == "includeIf" {
                format!("includeIf.gitdir:{}/.path", fixture.project.display())
            } else {
                "include.path".to_owned()
            };
            set_config(
                &fixture,
                &key,
                included.to_str().ok_or("driver path is not UTF-8")?,
            )?;
        }
        let (ancestor, lane) = divergence(&fixture, None)?;
        fs::create_dir_all(fixture.project.join(".git/info"))?;
        fs::write(fixture.project.join(".git/info/attributes"), NAMES_DRIVER)?;
        let live = assert_driver_never_runs(&fixture, &marker, ancestor, lane, scope)?;
        assert!(
            live,
            "{scope}: the driver must be reachable in a plain merge"
        );
    }
    Ok(())
}

#[test]
fn same_head_import_pins_survive_independent_publication_cleanup() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let first = AttemptId::from_bytes([31; 16]);
    let second = AttemptId::from_bytes([32; 16]);
    let source = Directory::open_anchor(&fixture.source)?;
    for attempt in [first, second] {
        super::settle_many(
            &fixture.git,
            fixture.worktree.repo(),
            Some(&source),
            fixture.head,
            &[],
            None,
            super::ImportScope {
                attempt,
                custody: None,
            },
        )?;
    }

    let first_pin = super::import_pin(first, fixture.head);
    let second_pin = super::import_pin(second, fixture.head);
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), &first_pin)?,
        fixture.head
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), &second_pin)?,
        fixture.head
    );

    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: fixture.head,
            attempt: first,
            history: LaneHistory::default(),
        },
    )?;
    assert!(super::resolve_ref(&fixture.git, fixture.worktree.repo(), &first_pin).is_err());
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), &second_pin)?,
        fixture.head,
        "publishing the first attempt must retain the sibling's same-head pin"
    );

    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: fixture.head,
            attempt: second,
            history: LaneHistory::default(),
        },
    )?;
    assert!(super::resolve_ref(&fixture.git, fixture.worktree.repo(), &second_pin).is_err());
    Ok(())
}

#[test]
fn object_source_binding_is_scoped_and_refuses_symlinked_candidates() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let (attempt, temporary) = crate::tests::scratch_layout(&root, AttemptId::from_bytes([3; 16]))?;
    let scratch = temporary.join("candidate-3");
    fs::create_dir_all(scratch.join("git-objects"))?;
    fs::create_dir_all(scratch.join("git-common"))?;
    let held = Directory::open_anchor(&attempt)?;
    assert!(super::bound_source(&held)?.is_none());
    assert!(super::object_binding(&held)?.is_none());
    assert!(super::bind(&held, &temporary.join("../escape")).is_err());
    super::bind(&held, &scratch)?;
    super::bind(&held, &scratch)?;
    assert!(super::bind(&held, &temporary.join("candidate-4")).is_err());
    let source = super::bound_source(&held)?.ok_or("source binding")?;
    assert!(
        source
            .objects
            .metadata()?
            .same_identity(&Directory::open_anchor(&scratch.join("git-objects"))?.metadata()?)
    );
    fs::rename(&scratch, temporary.join("retained"))?;
    assert!(
        !super::object_binding(&held)?.is_none(),
        "policy detection must not open reclaimed scratch"
    );
    symlink(temporary.join("retained"), &scratch)?;
    assert!(super::bound_source(&held).is_err());
    Ok(())
}

#[test]
fn shared_duplicate_object_is_never_replaced_or_chmodded() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let common = object_path(&fixture.common_objects(), fixture.base_blob);
    let duplicate = object_path(&fixture.source, fixture.base_blob);
    fs::create_dir_all(duplicate.parent().ok_or("duplicate parent")?)?;
    let bytes = fs::read(&common)?;
    let before = fs::metadata(&common)?;
    fs::write(duplicate, &bytes)?;
    fixture.import()?;
    let after = fs::metadata(&common)?;
    assert_eq!(before.ino(), after.ino());
    assert_eq!(before.mode(), after.mode());
    assert_eq!(before.modified()?, after.modified()?);
    assert_eq!(fs::read(common)?, bytes);
    Ok(())
}

#[test]
fn private_git_supports_stash_rebase_merge_and_gc_without_shared_metadata_changes() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_, scratch) = fixture.overlay()?;
    let common = fixture.project.join(".git");
    let config = fs::read(common.join("config"))?;
    let index = fs::read(fixture.worktree.repo().private_git_dir().join("index"))?;
    fixture.git_overlay(&scratch, &["reset", "--hard", &fixture.base.to_string()])?;
    fs::write(fixture.lane.join("file"), "stash me\n")?;
    fixture.git_overlay(&scratch, &["stash", "push", "-m", "private stash"])?;
    fixture.git_overlay(&scratch, &["stash", "pop"])?;
    fixture.git_overlay(&scratch, &["add", "file"])?;
    fixture.git_overlay(&scratch, &["commit", "-qm", "private change"])?;
    fixture.git_overlay(
        &scratch,
        &["checkout", "-qb", "side", &fixture.base.to_string()],
    )?;
    fs::write(fixture.lane.join("side"), "side\n")?;
    fixture.git_overlay(&scratch, &["add", "side"])?;
    fixture.git_overlay(&scratch, &["commit", "-qm", "side change"])?;
    fixture.git_overlay(&scratch, &["checkout", "lane"])?;
    // A branch switch must leave the linked registration's HEAD in step with
    // the lane: a stale ref makes Git treat that branch as held by another
    // worktree and refuse the checkout.
    let private_common = scratch.join("git-common");
    assert_eq!(
        fs::read(private_common.join("HEAD"))?,
        fs::read(
            private_common
                .join(provenant_core::LANE_GIT_WORKTREES_DIR)
                .join(provenant_core::LANE_GIT_REGISTRATION)
                .join("HEAD")
        )?
    );
    fixture.git_overlay(&scratch, &["rebase", "side"])?;
    fixture.git_overlay(&scratch, &["merge", "--no-ff", "side", "-m", "merge"])?;
    fixture.git_overlay(&scratch, &["gc"])?;
    assert_eq!(fs::read(common.join("config"))?, config);
    assert_eq!(
        fs::read(fixture.worktree.repo().private_git_dir().join("index"))?,
        index
    );
    assert_eq!(
        oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["rev-parse", "refs/heads/lane"]
        )?)?,
        fixture.base
    );
    fixture.head = oid(fixture.git_overlay(&scratch, &["rev-parse", "HEAD"])?)?;
    fixture.import()?;
    Ok(())
}

#[test]
fn unrelated_corrupt_shared_history_does_not_get_scanned() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let unrelated = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["hash-object", "-w", "--stdin"],
    )?)?;
    let path = object_path(&fixture.common_objects(), unrelated);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::write(path, b"corrupt unrelated object")?;
    fixture.import()?;
    Ok(())
}

#[test]
fn cancellation_kills_a_blocking_import_promptly() -> TestResult {
    use provenant_core::Clock;
    let fixture = Fixture::new("sha1")?;
    let clock = provenant_os::clock::SystemClock::new();
    let wrapper = fixture.root.join("blocking-git");
    let entered = fixture.root.join("entered");
    let fifo = fixture.root.join("import.fifo");
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor arg do\ncase \"$arg\" in push) mkfifo {} || exit 91; : > {}; exec /bin/cat {};; esac\ndone\nexec {} \"$@\"\n",
            quote(&fifo),
            quote(&entered),
            quote(&fifo),
            quote(&fixture.git)
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let cancel = CancelToken::new();
    let attempt_path = fixture.root.join("cancel-attempt");
    fs::create_dir(&attempt_path)?;
    let attempt = Directory::open_anchor(&attempt_path)?;
    std::thread::scope(|scope| -> TestResult {
        let worker = scope.spawn(|| {
            crate::settlement::with_cancellation(
                &attempt,
                crate::tests::exit().scope,
                &cancel,
                || {
                    super::settle_cancel(
                        &wrapper,
                        fixture.worktree.repo(),
                        Some(&Directory::open_anchor(&fixture.source)?),
                        fixture.import_attempt,
                        fixture.head,
                        Some(&cancel),
                        None,
                    )
                },
            )
        });
        let seen = provenant_test_support::wait_for(
            "import to start",
            Duration::from_secs(3),
            || entered.exists(),
            |seen| *seen,
        )
        .is_ok();
        let cancelled_at = clock.mono_now();
        let receipt = provenant_supervisor::custody::request_stop(
            attempt.try_clone()?,
            crate::tests::exit().scope,
            provenant_core::ActorId::from_bytes([2; 16]),
            provenant_supervisor::machine::StopReason::ExplicitCancellation,
        )?;
        assert_eq!(
            receipt,
            provenant_supervisor::custody::StopReceipt::Requested
        );
        assert!(worker.join().map_err(|_| "import panicked")?.is_err());
        assert!(
            clock
                .mono_now()
                .as_micros()
                .saturating_sub(cancelled_at.as_micros())
                < 10_000_000,
            "cancellation exceeded ten seconds"
        );
        assert!(seen, "never reached import");
        fixture.assert_not_published();
        Ok(())
    })?;
    Ok(())
}

fn sha1_bytes(bytes: &[u8]) -> TestResult<[u8; 20]> {
    use std::{io::Write, process::Stdio};
    let mut child = Command::new("/usr/bin/shasum")
        .args(["-a", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("digest input")?.write_all(bytes)?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let hex = std::str::from_utf8(&output.stdout)?
        .split_whitespace()
        .next()
        .ok_or("digest")?;
    let mut result = [0; 20];
    for (i, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)?;
    }
    Ok(result)
}

fn blob_name(bytes: &[u8]) -> TestResult<[u8; 20]> {
    let mut object = format!("blob {}\0", bytes.len()).into_bytes();
    object.extend_from_slice(bytes);
    sha1_bytes(&object)
}

fn git_oid(name: [u8; 20]) -> TestResult<GitOid> {
    let hex = name
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(GitOid::parse(&hex)?)
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// Stored DEFLATE blocks make the pack bytes explicit without a compressor
/// dependency. Every checksum remains valid in the forged pair, so only
/// per-entry object-name verification exposes the wrong content.
fn pack_pair(entries: &[(&[u8], [u8; 20])]) -> TestResult<(Vec<u8>, Vec<u8>)> {
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend_from_slice(&u32::try_from(entries.len())?.to_be_bytes());
    let mut index_entries = Vec::new();
    for (bytes, name) in entries {
        let offset = u32::try_from(pack.len())?;
        let start = pack.len();
        let mut size = bytes.len();
        let first = 0x30 | (size & 15) as u8;
        size >>= 4;
        pack.push(first | if size == 0 { 0 } else { 0x80 });
        while size != 0 {
            let value = (size & 127) as u8;
            size >>= 7;
            pack.push(value | if size == 0 { 0 } else { 0x80 });
        }
        pack.extend_from_slice(&[0x78, 0x01, 0x01]);
        let length = u16::try_from(bytes.len())?;
        pack.extend_from_slice(&length.to_le_bytes());
        pack.extend_from_slice(&(!length).to_le_bytes());
        pack.extend_from_slice(bytes);
        let (mut a, mut b) = (1_u32, 0_u32);
        for byte in *bytes {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        pack.extend_from_slice(&((b << 16) | a).to_be_bytes());
        index_entries.push((*name, crc32(&pack[start..]), offset));
    }
    let digest = sha1_bytes(&pack)?;
    pack.extend_from_slice(&digest);
    // Duplicate names deliberately index the first physical copy last, so
    // Git's normal name lookup resolves the correct first copy in that case.
    index_entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| right.2.cmp(&left.2)));
    let mut index = b"\xfftOc\0\0\0\x02".to_vec();
    for first in 0..=u8::MAX {
        let count = index_entries
            .iter()
            .filter(|entry| entry.0[0] <= first)
            .count();
        index.extend_from_slice(&u32::try_from(count)?.to_be_bytes());
    }
    for (name, _, _) in &index_entries {
        index.extend_from_slice(name);
    }
    for (_, crc, _) in &index_entries {
        index.extend_from_slice(&crc.to_be_bytes());
    }
    for (_, _, offset) in &index_entries {
        index.extend_from_slice(&offset.to_be_bytes());
    }
    index.extend_from_slice(&digest);
    index.extend_from_slice(&sha1_bytes(&index)?);
    Ok((pack, index))
}

/// Payloads ported from fix/object-retry-cap-2141. The source index lies about
/// object names. Git may exclude the hidden damaged bytes; the shared graph
/// must either remain untouched or contain exactly the selected valid content.
#[test]
fn wrong_content_duplicate_and_corrupt_non_first_pack_entry_never_enter_shared_store() -> TestResult
{
    for non_first in [false, true] {
        let fixture = Fixture::new("sha1")?;
        let correct = b"private lane blob\n";
        let wrong = b"forged lane bytes\n";
        let mut object = format!("blob {}\0", correct.len()).into_bytes();
        object.extend_from_slice(correct);
        let blob = sha1_bytes(&object)?;
        let first = b"independent first entry\n";
        let mut object = format!("blob {}\0", first.len()).into_bytes();
        object.extend_from_slice(first);
        let first_name = sha1_bytes(&object)?;
        let entries: Vec<(&[u8], [u8; 20])> = if non_first {
            fs::remove_file(object_path(&fixture.source, fixture.blob))?;
            vec![(correct, blob), (wrong, blob)]
        } else {
            vec![(first, first_name), (wrong, blob)]
        };
        let (pack, index) = pack_pair(&entries)?;
        let digest = pack[pack.len() - 20..]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let packs = fixture.source.join("pack");
        fs::create_dir_all(&packs)?;
        fs::write(packs.join(format!("pack-{digest}.pack")), &pack)?;
        fs::write(packs.join(format!("pack-{digest}.idx")), index)?;
        match fixture.import() {
            Err(_) => fixture.assert_not_published(),
            Ok(()) => {
                let content = git(
                    &fixture.git,
                    &fixture.home,
                    &fixture.project,
                    None,
                    &["show", &format!("{}:file", fixture.head)],
                )?;
                assert_eq!(content.stdout, correct);
                git(
                    &fixture.git,
                    &fixture.home,
                    &fixture.project,
                    None,
                    &["fsck", "--full"],
                )?;
            }
        }
        assert!(
            !fixture
                .common_objects()
                .join("pack")
                .join(format!("pack-{digest}.pack"))
                .exists()
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum IncomingPack {
    Malformed,
    Duplicate,
    Oversized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnpackStatus {
    Accepted,
    Refused,
}

impl IncomingPack {
    fn build(self) -> TestResult<(Vec<u8>, GitOid, Vec<GitOid>)> {
        match self {
            Self::Malformed => {
                let first = b"first entry";
                let second = b"second entry";
                let first_name = blob_name(first)?;
                let second_name = blob_name(second)?;
                let entries = [
                    (first.as_slice(), first_name),
                    (second.as_slice(), second_name),
                ];
                let (mut pack, _) = pack_pair(&entries)?;
                // Corrupt the non-first entry's DEFLATE checksum, then fix the
                // outer digest so Git checks the object stream itself.
                let end = pack.len();
                pack[end - 21] ^= 0xff;
                let digest = sha1_bytes(&pack[..end - 20])?;
                pack[end - 20..].copy_from_slice(&digest);
                Ok((
                    pack,
                    git_oid(first_name)?,
                    vec![git_oid(first_name)?, git_oid(second_name)?],
                ))
            }
            Self::Duplicate => {
                let bytes = b"duplicate blob\n";
                let name = blob_name(bytes)?;
                let (pack, _) = pack_pair(&[(bytes, name), (bytes, name)])?;
                Ok((pack, git_oid(name)?, vec![git_oid(name)?]))
            }
            Self::Oversized => {
                let bytes = vec![b'x'; 4096];
                let name = blob_name(&bytes)?;
                let (pack, _) = pack_pair(&[(&bytes, name)])?;
                Ok((pack, git_oid(name)?, vec![git_oid(name)?]))
            }
        }
    }

    fn receiver_cap(self, pack: &[u8], request: &[u8]) -> TestResult<u64> {
        let pack_bytes = u64::try_from(pack.len())?;
        let request_bytes = u64::try_from(request.len())?;
        match self {
            Self::Oversized => pack_bytes.checked_sub(1).ok_or_else(|| "empty pack".into()),
            Self::Malformed | Self::Duplicate => request_bytes
                .checked_add(1)
                .ok_or_else(|| "request size overflow".into()),
        }
    }
}

/// Refused incoming packs stay quarantined: no new shared object, pack, or
/// import ref may be published, regardless of which typed boundary rejects it.
#[test]
fn refused_received_packs_never_publish_objects_or_refs() -> TestResult {
    assert_eq!(unpack_status(b"000eunpack ok\n")?, UnpackStatus::Accepted);
    assert!(
        unpack_status(b"0000").is_err(),
        "missing unpack status refused"
    );
    for case in [
        (IncomingPack::Malformed, UnpackStatus::Refused),
        (IncomingPack::Duplicate, UnpackStatus::Refused),
        (IncomingPack::Oversized, UnpackStatus::Refused),
    ] {
        let fixture = Fixture::new("sha1")?;
        let (pack, tip, incoming_objects) = case.0.build()?;
        let attack_pin = super::import_pin(AttemptId::from_bytes([0xa7; 16]), tip);
        let request = receive_request(&pack, tip, &attack_pin);
        let cap = case.0.receiver_cap(&pack, &request)?;
        let output = receive_pack(&fixture, &request, cap)?;
        assert_eq!(unpack_status(&output.stdout)?, case.1, "{case:?}");
        fixture.assert_not_published();
        assert!(
            !fixture.project.join(".git").join(&attack_pin).exists(),
            "{:?} published its import ref",
            case.0
        );
        for incoming_object in incoming_objects {
            assert!(
                !object_path(&fixture.common_objects(), incoming_object).exists(),
                "{:?} published incoming object {incoming_object}",
                case.0
            );
        }
    }
    Ok(())
}

fn unpack_status(response: &[u8]) -> TestResult<UnpackStatus> {
    let mut offset: usize = 0;
    while offset < response.len() {
        let header_end = offset.checked_add(4).ok_or("pkt-line offset overflow")?;
        let header = response
            .get(offset..header_end)
            .ok_or("truncated pkt-line header")?;
        let length = usize::from_str_radix(std::str::from_utf8(header)?, 16)?;
        match length {
            0 => break,
            1 | 2 => offset = header_end,
            3 => return Err("invalid pkt-line length".into()),
            _ => {
                if length < 4 {
                    return Err("invalid pkt-line length".into());
                }
                let packet_end = offset.checked_add(length).ok_or("pkt-line size overflow")?;
                let payload = response
                    .get(header_end..packet_end)
                    .ok_or("truncated pkt-line payload")?;
                if let Some(status) = payload.strip_prefix(b"unpack ") {
                    let status = status
                        .strip_suffix(b"\n")
                        .ok_or("invalid unpack status line")?;
                    if status.is_empty() {
                        return Err("empty unpack status".into());
                    }
                    return Ok(if status == b"ok" {
                        UnpackStatus::Accepted
                    } else {
                        UnpackStatus::Refused
                    });
                }
                offset = packet_end;
            }
        }
    }
    Err("missing unpack status".into())
}

fn receive_request(pack: &[u8], tip: GitOid, reference: &str) -> Vec<u8> {
    let command = format!("{} {} {reference}\0report-status\n", "0".repeat(40), tip);
    let mut request = format!("{:04x}", command.len() + 4).into_bytes();
    request.extend_from_slice(command.as_bytes());
    request.extend_from_slice(b"0000");
    request.extend_from_slice(pack);
    request
}

fn receive_pack(fixture: &Fixture, request: &[u8], cap: u64) -> TestResult<Output> {
    use std::{io::Write, process::Stdio};
    let mut child = provenant_os::fixture::git_command_at(&fixture.git)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", "")
        .args(super::receiver_args(cap))
        .arg("--stateless-rpc")
        .arg(fixture.project.join(".git"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("receive input")?
        .write_all(request)?;
    Ok(child.wait_with_output()?)
}

#[test]
fn unmerged_private_index_without_merge_metadata_is_not_publishable() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (attempt, scratch) = fixture.overlay()?;
    let input = format!(
        "0 {}\tfile\n100644 {} 1\tfile\n100644 {} 2\tfile\n100644 {} 3\tfile\n",
        "0".repeat(40),
        fixture.base_blob,
        fixture.base_blob,
        fixture.blob
    );
    super::execute_bounded(
        &fixture.git,
        &scratch.join("git-common"),
        &fixture.lane,
        &super::args(&["update-index", "--index-info"]),
        None,
        super::Execution {
            input: Some(input.as_bytes()),
            ..Default::default()
        },
    )?;
    let host_index = fixture.worktree.repo().private_git_dir().join("index");
    let before = fs::read(&host_index)?;
    let source = super::bound_source(&attempt)?.ok_or("private source")?;
    assert!(super::merge_objects(&source, fixture.worktree.repo()).is_err());
    assert_eq!(fs::read(host_index)?, before);
    assert!(
        !fixture
            .git_overlay(&scratch, &["ls-files", "--unmerged"])?
            .stdout
            .is_empty()
    );
    Ok(())
}

#[test]
fn bounded_native_ref_lock_is_retried_until_git_publishes() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let repo = fixture.worktree.repo();
    let target = "refs/provenant/retry-lock";
    let lock = repo.common_git_dir().join(format!("{target}.lock"));
    fs::create_dir_all(lock.parent().ok_or("ref lock parent")?)?;
    fs::write(&lock, b"another Git mutation owns this lock")?;

    let marker = fixture.root.join("git-attempts");
    let wrapper = fixture.root.join("counting-git");
    let shell_quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf x >> {}\nexec {} \"$@\"\n",
            shell_quote(&marker),
            shell_quote(&fixture.git),
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;

    let release_lock = lock.clone();
    let wait_for_attempt = marker.clone();
    let releaser = std::thread::spawn(move || -> std::io::Result<()> {
        provenant_test_support::wait_for(
            "native Git lock retries",
            Duration::from_secs(2),
            || {
                fs::metadata(&wait_for_attempt)
                    .map(|metadata| metadata.len())
                    .unwrap_or_default()
            },
            |attempts| *attempts >= 2,
        )
        .map_err(std::io::Error::other)?;
        std::thread::sleep(Duration::from_millis(100));
        fs::remove_file(release_lock)
    });

    let result = super::execute_bounded(
        &wrapper,
        repo.common_git_dir(),
        repo.root_path(),
        &super::args(&["update-ref", target, &fixture.base.to_string()]),
        None,
        super::Execution {
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
    );
    releaser
        .join()
        .map_err(|_| std::io::Error::other("native lock release thread panicked"))??;
    result?;

    assert!(
        fs::read(&marker)?.len() >= 2,
        "the host Git command should be retried after its real ref-lock collision"
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, repo, target)?,
        fixture.base
    );
    Ok(())
}

#[test]
fn buffered_ref_retries_require_one_atomic_delete_transaction() {
    let valid = concat!(
        "start\n",
        "delete refs/provenant/import-extra/attempt/object\n",
        "prepare\n",
        "commit\n",
    )
    .as_bytes();
    let multiple = concat!(
        "start\n",
        "delete refs/provenant/import-extra/attempt/object\n",
        "prepare\n",
        "commit\n",
        "start\n",
        "delete refs/provenant/import-extra/attempt/object\n",
        "prepare\n",
        "commit\n",
    )
    .as_bytes();
    let mutating_prefix = concat!(
        "start\n",
        "delete refs/provenant/import-extra/attempt/object\n",
        "commit\n",
        "start\n",
        "delete refs/provenant/import-extra/attempt/object\n",
        "prepare\n",
        "commit\n",
    )
    .as_bytes();
    assert!(super::is_atomic_ref_transaction(valid));
    assert!(!super::is_atomic_ref_transaction(multiple));
    assert!(!super::is_atomic_ref_transaction(mutating_prefix));
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn clear_import_refs_removes_every_attempt_pin_in_one_transaction() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let repo = fixture.worktree.repo();
    let sibling = AttemptId::from_bytes([0x5a; 16]);
    let oid = fixture.base.to_string();
    let own: Vec<String> = (1..=3)
        .map(|index| {
            format!(
                "refs/provenant/import-extra/{}/object-{index}",
                fixture.import_attempt
            )
        })
        .collect();
    let foreign = format!("refs/provenant/import-extra/{sibling}/object");
    for reference in own.iter().chain(std::iter::once(&foreign)) {
        super::command(
            &fixture.git,
            repo.common_git_dir(),
            &fixture.lane,
            &super::args(&["update-ref", reference, &oid]),
            None,
        )?;
    }
    let marker = fixture.root.join("update-ref-attempts");
    let wrapper = fixture.root.join("counting-git");
    let shell_quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    // The executor places `--git-dir` and `-c` options before the subcommand,
    // so count `update-ref` wherever it appears rather than assuming `$1`.
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = update-ref ]; then printf x >> {}; fi\ndone\nexec {} \"$@\"\n",
            shell_quote(&marker),
            shell_quote(&fixture.git),
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;

    super::clear_import_refs(&wrapper, repo, fixture.import_attempt)?;

    assert_eq!(
        fs::read(&marker)?.len(),
        1,
        "an attempt's pins must be deleted in one batched update-ref process"
    );
    for reference in &own {
        assert!(
            super::command(
                &fixture.git,
                repo.common_git_dir(),
                &fixture.lane,
                &super::args(&["for-each-ref", reference]),
                None,
            )?
            .is_empty(),
            "{reference} survived cleanup"
        );
    }
    assert!(
        !super::command(
            &fixture.git,
            repo.common_git_dir(),
            &fixture.lane,
            &super::args(&["for-each-ref", &foreign]),
            None,
        )?
        .is_empty(),
        "another attempt's pin was removed"
    );
    Ok(())
}

#[test]
fn stopped_merge_retains_private_state_without_adoption_by_a_new_attempt() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    fs::write(fixture.project.join("file"), "conflicting main change\n")?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["add", "file"],
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["commit", "-qm", "main change"],
    )?;
    let merge_head = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", "HEAD"],
    )?)?;
    let (attempt, scratch) = fixture.overlay()?;
    let merge =
        fixture.git_overlay_raw(&scratch, &["merge", "--no-edit", &merge_head.to_string()])?;
    assert!(!merge.status.success(), "fixture merge must conflict");
    fs::write(fixture.lane.join("staged.txt"), "private staged content\n")?;
    fixture.git_overlay(&scratch, &["add", "staged.txt"])?;
    let staged_blob = oid(fixture.git_overlay(&scratch, &["rev-parse", ":staged.txt"])?)?;
    let metadata = scratch.join("git-common/MERGE_HEAD");
    let parent = fs::read(&metadata)?;
    assert_eq!(std::str::from_utf8(&parent)?.trim(), merge_head.to_string());
    let stages = fixture
        .git_overlay(&scratch, &["ls-files", "--unmerged", "-z"])?
        .stdout;
    assert!(!stages.is_empty());
    let working = fs::read(fixture.lane.join("file"))?;
    assert!(working.windows(7).any(|bytes| bytes == b"<<<<<<<"));
    let host_index = fixture.worktree.repo().private_git_dir().join("index");
    let source = super::bound_source(&attempt)?.ok_or("private source")?;
    let objects = super::merge_objects(&source, fixture.worktree.repo())?;
    let private_blob = object_path(&fixture.source, staged_blob);
    let original_blob = fs::read(&private_blob)?;
    fs::set_permissions(&private_blob, fs::Permissions::from_mode(0o600))?;
    fs::write(&private_blob, b"corrupt object")?;
    assert!(
        super::settle_many(
            &fixture.git,
            fixture.worktree.repo(),
            Some(&source.objects),
            fixture.head,
            &objects,
            None,
            super::ImportScope {
                attempt: fixture.import_attempt,
                custody: None,
            },
        )
        .is_err()
    );
    assert!(
        super::command(
            &fixture.git,
            fixture.worktree.repo().common_git_dir(),
            &fixture.lane,
            &super::args(&["cat-file", "-e", &format!("{staged_blob}^{{blob}}")]),
            None,
        )
        .is_err()
    );
    fs::write(&private_blob, original_blob)?;
    super::settle_many(
        &fixture.git,
        fixture.worktree.repo(),
        Some(&source.objects),
        fixture.head,
        &objects,
        None,
        super::ImportScope {
            attempt: fixture.import_attempt,
            custody: None,
        },
    )?;
    publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    let import_attempt = provenant_core::AttemptId::from_bytes([0; 16]);
    super::clear_import_refs(&fixture.git, fixture.worktree.repo(), import_attempt)?;
    assert!(
        super::command(
            &fixture.git,
            fixture.worktree.repo().common_git_dir(),
            &fixture.lane,
            &super::args(&[
                "for-each-ref",
                &format!("refs/provenant/import-extra/{import_attempt}")
            ]),
            None
        )?
        .is_empty()
    );
    super::command(
        &fixture.git,
        fixture.worktree.repo().common_git_dir(),
        &fixture.lane,
        &super::args(&["cat-file", "-e", &format!("{staged_blob}^{{blob}}")]),
        None,
    )?;
    assert!(host_index.is_file());
    assert!(
        !fixture
            .worktree
            .repo()
            .private_git_dir()
            .join("MERGE_HEAD")
            .exists()
    );
    assert!(
        super::command(
            &fixture.git,
            fixture.worktree.repo().private_git_dir(),
            &fixture.lane,
            &super::args(&["ls-files", "--unmerged", "-z"]),
            None
        )?
        .is_empty()
    );
    assert_eq!(fs::read(&metadata)?, parent);
    assert_eq!(
        fixture
            .git_overlay(&scratch, &["ls-files", "--unmerged", "-z"])?
            .stdout,
        stages
    );
    assert_eq!(fs::read(fixture.lane.join("file"))?, working);
    let native_before = fs::read(&host_index)?;
    let (next_attempt_path, next_temporary) =
        crate::tests::scratch_layout(&fixture.state, AttemptId::from_bytes([13; 16]))?;
    let next_scratch = next_temporary.join("candidate-0");
    fs::create_dir_all(&next_scratch)?;
    let next_attempt = Directory::open_anchor(&next_attempt_path)?;
    super::prepare_bound(
        &fixture.git,
        fixture.worktree.repo(),
        &next_attempt,
        &next_scratch,
        "refs/heads/lane",
        fixture.head,
    )?;
    assert!(
        fixture
            .git_overlay(&next_scratch, &["ls-files", "--unmerged", "-z"])?
            .stdout
            .is_empty()
    );
    assert!(!next_scratch.join("git-common/MERGE_HEAD").exists());
    assert_eq!(fs::read(&host_index)?, native_before);
    assert_eq!(fs::read(&metadata)?, parent);
    assert!(
        !fixture
            .worktree
            .repo()
            .private_git_dir()
            .join("MERGE_HEAD")
            .exists()
    );
    assert_eq!(
        super::command(
            &fixture.git,
            fixture.worktree.repo().private_git_dir(),
            &fixture.lane,
            &super::args(&["ls-files", "--unmerged", "-z"]),
            None
        )?,
        Vec::<u8>::new(),
    );
    Ok(())
}

#[test]
fn native_index_advance_keeps_private_flags_and_exposes_worktree_edits() -> TestResult {
    for options in [
        vec!["--skip-worktree"],
        vec!["--assume-unchanged"],
        vec!["--skip-worktree", "--assume-unchanged"],
    ] {
        let mut fixture = Fixture::new("sha1")?;
        let (_attempt, scratch) = fixture.overlay()?;
        for flag in &options {
            fixture.git_overlay(&scratch, &["update-index", flag, "file"])?;
        }
        let hidden = fixture.git_overlay(&scratch, &["ls-files", "-v"])?;
        let expected = match options.as_slice() {
            ["--skip-worktree"] => b"S file\n".as_slice(),
            ["--assume-unchanged"] => b"h file\n".as_slice(),
            _ => b"s file\n".as_slice(),
        };
        assert_eq!(hidden.stdout, expected);
        fixture.import()?;
        publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
        assert_eq!(
            fixture.git_overlay(&scratch, &["ls-files", "-v"])?.stdout,
            expected
        );
        fs::write(fixture.lane.join("file"), "hidden uncommitted edit\n")?;
        let flags = git(
            &fixture.git,
            &fixture.home,
            &fixture.lane,
            None,
            &["ls-files", "-v"],
        )?;
        assert_eq!(flags.stdout, b"H file\n");
        let status = git(
            &fixture.git,
            &fixture.home,
            &fixture.lane,
            None,
            &["status", "--porcelain"],
        )?;
        assert_eq!(status.stdout, b" M file\n");
    }
    Ok(())
}

fn publish_tip(
    fixture: &Fixture,
    head: GitOid,
    attempt: AttemptId,
) -> TestResult<super::Published> {
    Ok(publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head,
            attempt,
            history: LaneHistory::default(),
        },
    )?)
}

/// Publish with the same durable checkpoint the writer uses, captured here in
/// a cell so resume tests can replay what the attempt recorded before its CAS.
fn publish_recorded(
    fixture: &Fixture,
    head: GitOid,
    attempt: AttemptId,
    recorded: &mut Option<GitOid>,
) -> crate::Result<super::Published> {
    super::publish_branch(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head,
            attempt,
            history: LaneHistory::default(),
        },
        |_, tip| {
            *recorded = Some(tip);
            Ok(())
        },
    )
}

/// A sibling lane's commit changing `file`, built through the native index and
/// worktree, which are restored so the test controls where the index stands.
fn sibling_commit(fixture: &Fixture, parent: GitOid, content: &str) -> TestResult<GitOid> {
    let native = |args: &[&str]| git(&fixture.git, &fixture.home, &fixture.lane, None, args);
    let index = fixture.worktree.repo().private_git_dir().join("index");
    let saved_index = fs::read(&index)?;
    let saved_file = fs::read(fixture.lane.join("file"))?;
    fs::write(fixture.lane.join("file"), content)?;
    native(&["add", "file"])?;
    let tree = String::from_utf8(native(&["write-tree"])?.stdout)?;
    let commit = oid(native(&[
        "commit-tree",
        tree.trim(),
        "-p",
        &parent.to_string(),
        "-m",
        "sibling lane",
    ])?)?;
    fs::write(&index, saved_index)?;
    fs::write(fixture.lane.join("file"), saved_file)?;
    Ok(commit)
}

fn publish_indexed(
    fixture: &Fixture,
    head: GitOid,
    attempt: AttemptId,
) -> TestResult<(super::Published, super::IndexSync)> {
    Ok(super::publish_checkout(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head,
            attempt,
            history: LaneHistory::default(),
        },
        true,
        |_| Ok(()),
    )?)
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn native_index_follows_publications_after_a_host_commit_and_reset() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let (_, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    let native = |args: &[&str]| git(&fixture.git, &fixture.home, &fixture.lane, None, args);
    assert_eq!(sync, super::IndexSync::Synced);
    assert!(
        native(&["diff", "--cached", "--name-only"])?
            .stdout
            .is_empty()
    );

    for (step, expected) in [
        (1, "after a host commit"),
        (2, "after a host reset"),
        (3, "next lane"),
    ] {
        match step {
            1 => {
                fs::write(fixture.lane.join("file"), "host committed blob\n")?;
                native(&["add", "file"])?;
                native(&["commit", "-m", "host commit"])?;
            }
            2 => {
                let reset = sibling_commit(&fixture, fixture.head, "host reset blob\n")?;
                native(&["reset", "--hard", &reset.to_string()])?;
            }
            _ => {}
        }
        let before = oid(native(&["rev-parse", "HEAD"])?)?;
        let head = sibling_commit(&fixture, before, expected)?;
        let (published, sync) = publish_indexed(&fixture, head, AttemptId::from_bytes([step; 16]))?;
        assert_eq!(published.previous, before);
        assert_eq!(sync, super::IndexSync::Synced, "{expected}");
        assert!(
            native(&["diff", "--cached", "--name-only"])?
                .stdout
                .is_empty()
        );
        assert_eq!(native(&["show", ":file"])?.stdout, expected.as_bytes());
    }
    Ok(())
}

#[test]
fn native_index_prepare_disables_split_index_expiry() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let native = |args: &[&str]| git(&fixture.git, &fixture.home, &fixture.lane, None, args);
    native(&["config", "core.splitIndex", "true"])?;
    native(&["config", "splitIndex.sharedIndexExpire", "now"])?;
    native(&["update-index", "--split-index"])?;
    let index = fixture.worktree.repo().private_git_dir().join("index");
    let shared = fixture.worktree.repo().private_git_dir();
    assert!(fs::read(&index)?.starts_with(b"DIRC"));
    assert!(fs::read_dir(shared)?.any(|entry| {
        entry
            .map(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("sharedindex.")
            })
            .unwrap_or(false)
    }));

    let (_, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    assert_eq!(sync, super::IndexSync::Synced);
    assert!(native(&["status", "--porcelain"])?.status.success());
    assert!(native(&["ls-files", "--stage"])?.status.success());
    Ok(())
}

#[test]
fn native_index_advance_preserves_original_mtime() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let index = fixture.worktree.repo().private_git_dir().join("index");
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(&index)?.set_times(fs::FileTimes::new().set_modified(old))?;
    let original = fs::metadata(&index)?;
    let expected = (original.mtime(), original.mtime_nsec());
    let (_, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    assert_eq!(sync, super::IndexSync::Synced);
    let installed = fs::metadata(index)?;
    assert_eq!((installed.mtime(), installed.mtime_nsec()), expected);
    Ok(())
}

#[test]
fn native_index_advance_preserves_original_mode() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let index = fixture.worktree.repo().private_git_dir().join("index");
    fs::set_permissions(&index, fs::Permissions::from_mode(0o640))?;
    let (_, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    assert_eq!(sync, super::IndexSync::Synced);
    assert_eq!(fs::metadata(index)?.mode() & 0o7777, 0o640);
    Ok(())
}

#[test]
fn sparse_checkout_does_not_mark_absent_committed_files_uncommitted() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let native = |args: &[&str]| git(&fixture.git, &fixture.home, &fixture.lane, None, args);
    native(&["reset", "--hard", &fixture.base.to_string()])?;
    fs::create_dir_all(fixture.lane.join("inside"))?;
    fs::create_dir_all(fixture.lane.join("outside"))?;
    fs::write(fixture.lane.join("inside/visible"), "visible\n")?;
    fs::write(fixture.lane.join("outside/hidden"), "hidden\n")?;
    native(&["add", "inside/visible", "outside/hidden"])?;
    native(&["commit", "-qm", "sparse checkout fixture"])?;
    native(&["sparse-checkout", "init", "--cone"])?;
    native(&["sparse-checkout", "set", "inside"])?;

    let sparse = crate::writer::sparse_checkout_paths(&fixture.git, fixture.worktree.repo())?;
    assert!(sparse.contains(b"outside/hidden".as_slice()));
    assert!(!sparse.contains(b"inside/visible".as_slice()));

    let index = fixture.root.join("fresh-index");
    let run = |arguments: &[&str]| {
        super::execute_bounded(
            &fixture.git,
            fixture.worktree.repo().private_git_dir(),
            &fixture.lane,
            &super::args(arguments),
            None,
            super::Execution {
                index_file: Some(&index),
                ..super::Execution::default()
            },
        )
    };
    run(&["read-tree", "HEAD"])?;
    let status = run(&[
        "--no-optional-locks",
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
    ])?;
    assert!(
        status
            .windows(b"outside/hidden".len())
            .any(|part| part == b"outside/hidden")
    );
    let filtered =
        crate::writer::filter_sparse_checkout_paths(vec![b"outside/hidden".to_vec()], &sparse);
    assert!(filtered.is_empty());
    Ok(())
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn unreadable_native_index_is_an_advisory_result_and_is_left_alone() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let index = fixture.worktree.repo().private_git_dir().join("index");
    fs::write(&index, b"invalid index")?;
    assert!(matches!(
        publish_indexed(&fixture, fixture.head, fixture.import_attempt)?.1,
        super::IndexSync::OutOfSync(_)
    ));
    assert_eq!(fs::read(&index)?, b"invalid index");
    fs::remove_file(&index)?;
    assert!(matches!(
        publish_indexed(&fixture, fixture.head, fixture.import_attempt)?.1,
        super::IndexSync::OutOfSync(_)
    ));
    assert!(!index.exists());
    Ok(())
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn native_index_refuses_replay_even_when_it_still_equals_the_previous_tree() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let index = fixture.worktree.repo().private_git_dir().join("index");
    let before = fs::read(&index)?;
    // Simulate interruption after CAS but before installation. An undo
    // staged after a successful installation has the same tree.
    publish_tip(&fixture, fixture.head, fixture.import_attempt)?;
    let (_, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    assert!(matches!(sync, super::IndexSync::OutOfSync(_)));
    assert_eq!(fs::read(index)?, before);
    Ok(())
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn native_index_held_by_host_stays_untouched_through_publish_and_resume() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let repo = fixture.worktree.repo();
    let index = repo.private_git_dir().join("index");
    let before = fs::read(&index)?;
    let lock = index.with_extension("lock");
    fs::write(&lock, b"host pending write")?;
    let (published, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    assert_eq!(published.tip, fixture.head);
    assert!(matches!(sync, super::IndexSync::OutOfSync(_)));
    // A crash after CAS also leaves a lock with no provable owner.
    // A resume must still report it, never clear or install its payload.
    let (_, resumed) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    let super::IndexSync::OutOfSync(notice) = resumed else {
        return Err("missing interrupted index warning".into());
    };
    assert!(notice.reason.contains("index.lock"));
    assert_eq!(fs::read(&lock)?, b"host pending write");
    assert_eq!(fs::read(&index)?, before);
    fs::remove_file(lock)?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.lane,
        None,
        &["rm", "--cached", "-f", "file"],
    )?;
    let staged = fs::read(&index)?;
    publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
    assert_eq!(fs::read(index)?, staged);
    Ok(())
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn native_index_lock_excludes_git_staging_and_is_discarded_on_failed_cas() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, _) = fixture.overlay()?;
    fixture.import()?;
    let repo = fixture.worktree.repo();
    let index = repo.private_git_dir().join("index");
    let before = fs::read(&index)?;
    let wrapper = fixture.root.join("race-git");
    // Interpose a real Git staging command at the branch CAS. Have the CAS
    // fail after the probe so no prepared index may be installed.
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
for arg do
    if [ "$arg" = --stdin ]; then
        '{}' -C '{}' add file 2>'{}'
        exit 1
    fi
done
exec '{}' "$@"
"#,
            fixture.git.display(),
            fixture.lane.display(),
            fixture.root.join("probe").display(),
            fixture.git.display()
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    assert!(
        super::publish_checkout(
            &wrapper,
            repo,
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: fixture.base,
                launch_ref: None,
                head: fixture.head,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
            true,
            |_| Ok(())
        )
        .is_err()
    );
    assert!(fs::read_to_string(fixture.root.join("probe"))?.contains("index.lock"));
    assert_eq!(before, fs::read(&index)?);
    assert!(!index.with_extension("lock").exists());
    assert_eq!(
        super::resolve_ref(&fixture.git, repo, "refs/heads/lane")?,
        fixture.base
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn native_index_advance_keeps_host_staging_without_lane_inverses() -> TestResult {
    for path in ["file", "native-only"] {
        let mut fixture = Fixture::new("sha1")?;
        let (_attempt, scratch) = fixture.overlay()?;
        fixture.import()?;
        let native = |args: &[&str]| git(&fixture.git, &fixture.home, &fixture.lane, None, args);
        fs::write(fixture.lane.join(path), "native staged snapshot\n")?;
        native(&["add", path])?;
        fs::write(fixture.lane.join(path), "working version after staging\n")?;
        let index = fixture.worktree.repo().private_git_dir().join("index");
        let staged_index = fs::read(&index)?;
        let private_index = fs::read(scratch.join("git-common/index"))?;
        let (_, sync) = publish_indexed(&fixture, fixture.head, fixture.import_attempt)?;
        if path == "file" {
            let super::IndexSync::OutOfSync(report) = sync else {
                return Err("overlapping staging must warn and be retained".into());
            };
            assert_eq!(report.paths, vec![path.to_owned()]);
            assert_eq!(fs::read(&index)?, staged_index);
        } else {
            assert_eq!(sync, super::IndexSync::Synced);
            assert_eq!(
                native(&["diff", "--cached", "--name-only", "-z"])?.stdout,
                b"native-only\0"
            );
            assert_eq!(
                native(&["show", ":file"])?.stdout,
                native(&["show", "HEAD:file"])?.stdout
            );
        }
        assert_eq!(
            native(&["show", &format!(":{path}")])?.stdout,
            b"native staged snapshot\n"
        );
        assert_eq!(fs::read(scratch.join("git-common/index"))?, private_index);
        assert_eq!(
            fs::read(fixture.lane.join(path))?,
            b"working version after staging\n"
        );
    }
    Ok(())
}

#[test]
fn publication_rechecks_already_published_branch_before_removing_import_ref() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (attempt, _) = fixture.overlay()?;
    let source = super::bound_source(&attempt)?.ok_or("private view")?;
    super::settle(
        &fixture.git,
        fixture.worktree.repo(),
        Some(&source.objects),
        fixture.head,
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["update-ref", "refs/heads/lane", &fixture.head.to_string()],
    )?;
    let wrapper = fixture.root.join("moving-git");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n'{}' \"$@\" || exit $?\nfor arg do\n  if [ \"$arg\" = merge-base ]; then '{}' --git-dir '{}' update-ref refs/heads/lane '{}'; break; fi\ndone\n",
            fixture.git.display(),
            fixture.git.display(),
            fixture.project.join(".git").display(),
            fixture.base
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    assert!(
        publish_plain(
            &wrapper,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: fixture.base,
                launch_ref: None,
                head: fixture.head,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
        )
        .is_err()
    );
    assert_eq!(
        super::resolve_ref(
            &fixture.git,
            fixture.worktree.repo(),
            &super::import_pin(fixture.import_attempt, fixture.head)
        )?,
        fixture.head
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        fixture.base
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#settlement
fn unrooted_history_warns_by_default_and_each_configured_value_decides() -> TestResult {
    use provenant_config::{HistoryEffect, Setting};
    use provenant_records::Layer;
    let fixture = Fixture::new("sha1")?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let prior = child_of(&fixture, fixture.base, "unique prior branch work")?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["update-ref", "refs/heads/lane", &prior.to_string()],
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "update-ref",
            "refs/provenant/lane-base/test",
            &prior.to_string(),
        ],
    )?;
    fs::write(fixture.project.join("file"), "different orphan contents\n")?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["add", "file"],
    )?;
    let orphan_tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["write-tree"],
    )?)?;
    assert_ne!(tree, orphan_tree);
    let orphan = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["commit-tree", &orphan_tree.to_string(), "-m", "orphan"],
    )?)?;
    super::settle(
        &fixture.git,
        fixture.worktree.repo(),
        Some(&Directory::open_anchor(&fixture.source)?),
        orphan,
    )?;
    let history = |value| LaneHistory {
        unrooted_tip: Setting {
            value,
            source: Layer::Project,
        },
        ..LaneHistory::default()
    };
    let refusal = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: prior,
            launch_ref: None,
            head: orphan,
            attempt: fixture.import_attempt,
            history: history(HistoryEffect::Refuse),
        },
    );
    assert!(matches!(
        refusal,
        Err(crate::RunError::LaneTipUnrooted(ref cause))
            if cause.tip == orphan
                && cause.base == prior
                && cause.launch_ref.is_none()
                && cause.setting.contains("lanes.history.unrooted_tip = refuse")
                && cause.setting.contains("source: project")
    ));
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        prior
    );
    for value in [HistoryEffect::Warn, HistoryEffect::Off] {
        // Each value is judged from the same prior tip; otherwise the previous
        // iteration's published tip would count as the known host lane branch.
        update_ref(&fixture, "refs/heads/lane", prior)?;
        let ancestor = publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: prior,
                launch_ref: None,
                head: orphan,
                attempt: fixture.import_attempt,
                history: history(value),
            },
        )?
        .ancestor;
        assert_eq!(ancestor, super::Ancestor::Unrooted);
        assert_eq!(
            super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
            orphan
        );
    }
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["update-ref", "-d", "refs/provenant/lane-base/test"],
    )?;
    fixture.collect_shared_objects()?;
    assert_eq!(
        super::resolve_ref(
            &fixture.git,
            fixture.worktree.repo(),
            &format!("refs/provenant/recovery/{prior}")
        )?,
        prior
    );
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["cat-file", "-e", &format!("{prior}^{{commit}}")],
    )?;
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#settlement
fn publication_pins_symbolic_recovery_ref_through_collection() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let prior = child_of(&fixture, fixture.base, "displaced work")?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let orphan = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["commit-tree", &tree.to_string(), "-m", "orphan"],
    )?)?;
    let recovery = format!("refs/provenant/recovery/{prior}");
    let target = "refs/heads/recovery-target";
    let pin = "refs/provenant/lane-base/test";
    for reference in ["refs/heads/lane", target, pin] {
        update_ref(&fixture, reference, prior)?;
    }
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["symbolic-ref", &recovery, target],
    )?;
    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: prior,
            launch_ref: None,
            head: orphan,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?;
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), target)?,
        prior
    );
    update_ref(&fixture, target, orphan)?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["update-ref", "-d", pin],
    )?;
    fixture.collect_shared_objects()?;
    let refs = git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["for-each-ref", "--format=%(symref)", &recovery],
    )?;
    assert_eq!(refs.stdout, b"\n");
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), &recovery)?,
        prior
    );
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["cat-file", "-e", &format!("{prior}^{{commit}}")],
    )?;
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#settlement
fn publication_refuses_conflicting_recovery_ref_atomically() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let prior = child_of(&fixture, fixture.base, "displaced work")?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let orphan = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["commit-tree", &tree.to_string(), "-m", "orphan"],
    )?)?;
    let recovery = format!("refs/provenant/recovery/{prior}");
    update_ref(&fixture, "refs/heads/lane", prior)?;
    update_ref(&fixture, &recovery, fixture.base)?;
    assert!(
        publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: prior,
                launch_ref: None,
                head: orphan,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
        )
        .is_err()
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        prior
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), &recovery)?,
        fixture.base
    );
    Ok(())
}

// Child of `parent` with the base tree, so a rebase needs no checkout.
fn child_of(fixture: &Fixture, parent: GitOid, message: &str) -> TestResult<GitOid> {
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "commit-tree",
            &tree.to_string(),
            "-p",
            &parent.to_string(),
            "-m",
            message,
        ],
    )?)
}

// The base tree with `files` written over it, staged through the host index so
// a test never checks out.
fn tree_with(fixture: &Fixture, files: &[(&str, &str)]) -> TestResult<GitOid> {
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["read-tree", &fixture.base.to_string()],
    )?;
    for &(path, contents) in files {
        fs::write(fixture.project.join(path), contents)?;
        git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["add", "--", path],
        )?;
    }
    oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["write-tree"],
    )?)
}

fn commit_of(
    fixture: &Fixture,
    tree: GitOid,
    parent: Option<GitOid>,
    message: &str,
) -> TestResult<GitOid> {
    let tree = tree.to_string();
    let parent = parent.map(|parent| parent.to_string());
    let mut args = vec!["commit-tree", tree.as_str()];
    if let Some(parent) = parent.as_deref() {
        args.extend(["-p", parent]);
    }
    args.extend(["-m", message]);
    oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &args,
    )?)
}

const SHARED: &str = "1\n2\n3\n4\n5\n6\n7\n";

/// A script that records that Git ran it by creating the marker it returns
/// beside it. Wired as a merge driver or a filter, the marker is the proof.
fn recording_script(fixture: &Fixture, name: &str) -> TestResult<(PathBuf, PathBuf)> {
    let marker = fixture.root.join(format!("{name}-ran"));
    let script = fixture.root.join(format!("{name}.sh"));
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
    Ok((script, marker))
}

fn set_config(fixture: &Fixture, key: &str, value: &str) -> TestResult {
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["config", "--local", key, value],
    )?;
    Ok(())
}

/// Configure merge driver `name` as a recording script; returns its marker.
fn recording_driver(fixture: &Fixture, name: &str) -> TestResult<PathBuf> {
    let (script, marker) = recording_script(fixture, "driver")?;
    set_config(
        fixture,
        &format!("merge.{name}.driver"),
        &format!("{} %O %A %B", script.display()),
    )?;
    Ok(marker)
}

/// A host branch and a lane tip that each changed a different line of one file
/// since a shared ancestor, so a text merge is clean. Leaves `refs/heads/lane`
/// at the host tip and returns the ancestor and the lane tip. `attributes` is
/// committed on all three commits and staged in the checkout.
fn divergence(fixture: &Fixture, attributes: Option<&str>) -> TestResult<(GitOid, GitOid)> {
    let commit = |content: &str, parent: GitOid, message: &str| -> TestResult<GitOid> {
        let mut files = vec![("shared", content)];
        if let Some(attributes) = attributes {
            files.push((".gitattributes", attributes));
        }
        commit_of(fixture, tree_with(fixture, &files)?, Some(parent), message)
    };
    let ancestor = commit(SHARED, fixture.base, "shared ancestor")?;
    let host = commit(&SHARED.replacen('1', "H", 1), ancestor, "host edit")?;
    let lane = commit(&SHARED.replacen('7', "L", 1), ancestor, "lane edit")?;
    update_ref(fixture, "refs/heads/lane", host)?;
    Ok((ancestor, lane))
}

fn publish_diverged(
    fixture: &Fixture,
    ancestor: GitOid,
    lane: GitOid,
) -> crate::Result<super::Published> {
    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: ancestor,
            launch_ref: None,
            head: lane,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )
}

fn lane_branch(fixture: &Fixture) -> TestResult<GitOid> {
    Ok(super::resolve_ref(
        &fixture.git,
        fixture.worktree.repo(),
        "refs/heads/lane",
    )?)
}

/// Whether Git itself, merging this pair with nothing neutralised, runs the
/// recording driver. Which attribute sources `git merge-tree` reads differs by
/// Git version and by how it is invoked, so a vector is judged live by running
/// it the way the host merge does (the repository's Git directory named, the
/// repository root as the working directory), not by assuming it.
fn plain_merge_runs_the_driver(fixture: &Fixture, marker: &Path, lane: GitOid) -> TestResult<bool> {
    let host = lane_branch(fixture)?;
    let repo = fixture.worktree.repo();
    let git_dir = repo
        .common_git_dir()
        .to_str()
        .ok_or("Git directory is not UTF-8")?;
    git(
        &fixture.git,
        &fixture.home,
        repo.root_path(),
        None,
        &[
            "--git-dir",
            git_dir,
            "merge-tree",
            "--write-tree",
            "--no-messages",
            &host.to_string(),
            &lane.to_string(),
        ],
    )?;
    let ran = marker.exists();
    if ran {
        fs::remove_file(marker)?;
    }
    Ok(ran)
}

/// The host merge of `lane` never runs the recording driver. When Git would run
/// it for this pair, the merge ends in the existing conflict outcome naming
/// `shared` and leaves the branch where it was; when Git would not, the
/// divergence merges cleanly. Returns whether the vector was live, so a caller
/// can require that the sources every Git reads were.
fn assert_driver_never_runs(
    fixture: &Fixture,
    marker: &Path,
    ancestor: GitOid,
    lane: GitOid,
    label: &str,
) -> TestResult<bool> {
    let live = plain_merge_runs_the_driver(fixture, marker, lane)?;
    let host = lane_branch(fixture)?;
    let outcome = publish_diverged(fixture, ancestor, lane);
    assert!(!marker.exists(), "{label}: the driver ran");
    if live {
        let error = outcome.expect_err(&format!(
            "{label}: a path that names a driver conflicts instead of running it"
        ));
        assert!(
            matches!(
                error,
                crate::RunError::PublicationConflict { ref conflicting_files, ref setting }
                    if conflicting_files.iter().map(String::as_str).eq(["shared"])
                        && setting.contains("lanes.history.rebase = allow")
            ),
            "{label}: {error}"
        );
        assert_eq!(lane_branch(fixture)?, host, "{label}: the branch moved");
    } else {
        assert!(outcome?.merged, "{label}: an unnamed driver merges cleanly");
    }
    Ok(live)
}

fn update_ref(fixture: &Fixture, reference: &str, value: GitOid) -> TestResult {
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["update-ref", reference, &value.to_string()],
    )?;
    Ok(())
}

#[test]
fn unrooted_tip_refuses_only_under_its_refuse_setting() -> TestResult {
    use provenant_config::{HistoryEffect, Setting};
    use provenant_records::Layer;
    let fixture = Fixture::new("sha1")?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let orphan = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["commit-tree", &tree.to_string(), "-m", "orphan"],
    )?)?;
    let history = LaneHistory {
        unrooted_tip: Setting {
            value: HistoryEffect::Refuse,
            source: Layer::Host,
        },
        ..LaneHistory::default()
    };
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: Some("integration"),
            head: orphan,
            attempt: fixture.import_attempt,
            history,
        },
    )
    .expect_err("an unrooted tip is refused");
    assert!(error.import_refusal_is_final());
    let message = error.to_string();
    assert!(message.contains(&orphan.to_string()), "{message}");
    assert!(message.contains(&fixture.base.to_string()), "{message}");
    assert!(message.contains("launch ref integration"), "{message}");
    assert!(
        message.contains("lanes.history.unrooted_tip = refuse (source: host)"),
        "{message}"
    );
    // A lost branch CAS depends on a branch that can move, so a retry can
    // change its answer: it must stay retryable.
    assert!(!super::invalid().import_refusal_is_final());
    Ok(())
}

#[test]
fn successful_git_import_with_graft_hint_keeps_result_and_other_stderr_refuses() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let wrapper = fixture.root.join("git-with-hint");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' 'hint: Support for <GIT_DIR>/info/grafts is deprecated' >&2\nexec '{}' \"$@\"\n",
            fixture.git.display()
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    super::require_commit(
        &wrapper,
        fixture.worktree.repo().common_git_dir(),
        fixture.worktree.repo().root_path(),
        fixture.base,
        None,
        None,
    )?;
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' 'error: corrupt object' >&2\nexec '{}' \"$@\"\n",
            fixture.git.display()
        ),
    )?;
    assert!(
        super::require_commit(
            &wrapper,
            fixture.worktree.repo().common_git_dir(),
            fixture.worktree.repo().root_path(),
            fixture.base,
            None,
            None,
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn git_advice_is_stripped_from_stderr() {
    let stderr = b"hint: Support for <GIT_DIR>/info/grafts is deprecated\nhint: and will be removed in a future Git version.\n";
    assert!(super::only_git_advice(stderr));
    assert!(super::strip_git_advice(stderr).is_empty());

    let mixed = b"hint: advice line\nwarning: non-advice warning\nhint: another hint\n";
    assert!(!super::only_git_advice(mixed));
    assert_eq!(
        super::strip_git_advice(mixed),
        b"warning: non-advice warning"
    );
}

#[test]
fn every_publication_refusal_is_final_for_settlement() {
    let oid = GitOid::Sha1([7; 20]);
    let refusals = [
        crate::RunError::PublicationDiverged {
            setting: "lanes.history.rebase".into(),
        },
        crate::RunError::PublicationConflict {
            conflicting_files: Vec::new(),
            setting: "lanes.history.rebase".into(),
        },
        crate::RunError::PublicationUnrelated {
            setting: "lanes.history.rebase".into(),
        },
        crate::RunError::PublicationRewound {
            branch_tip: oid,
            base: oid,
        },
        crate::RunError::LaneTipUnrooted(Box::new(crate::LaneTipRefusal {
            tip: oid,
            base: oid,
            launch_ref: None,
            setting: "lanes.history.unrooted_tip".into(),
        })),
    ];
    for error in refusals {
        assert!(error.is_publication_refusal(), "{error}");
        // One definition: settlement seals a publication refusal at once
        // instead of retrying a branch its own retry cannot change, and retains
        // the private Git for explicit host recovery.
        assert!(error.import_refusal_is_final(), "{error}");
    }
    // A lost branch CAS depends on a branch that can move, so it stays
    // retryable and is never a publication refusal.
    assert!(!super::invalid().import_refusal_is_final());
    assert!(!super::invalid().is_publication_refusal());
}

#[test]
fn publication_accepts_a_rebase_onto_a_pushed_non_default_branch() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let lane_base = child_of(&fixture, fixture.base, "lane start")?;
    let feature = child_of(&fixture, fixture.base, "pushed feature branch")?;
    let rebased = child_of(&fixture, feature, "rebased lane")?;
    update_ref(&fixture, "refs/heads/lane", lane_base)?;
    update_ref(&fixture, "refs/remotes/origin/feature", feature)?;
    let ancestor = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: lane_base,
            launch_ref: None,
            head: rebased,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?
    .ancestor;
    assert_eq!(
        ancestor,
        super::Ancestor::Known {
            reference: "refs/remotes/origin/feature".into(),
            oid: feature
        }
    );
    let warning = ancestor
        .warning("refs/heads/lane", lane_base, rebased)
        .ok_or("a rebase warns")?;
    assert!(warning.contains("refs/remotes/origin/feature"), "{warning}");
    assert!(warning.contains(&lane_base.to_string()), "{warning}");
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        rebased
    );
    let reflog = git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["reflog", "show", "--format=%gs", "refs/heads/lane"],
    )?;
    assert!(
        String::from_utf8_lossy(&reflog.stdout)
            .contains("descends from refs/remotes/origin/feature"),
        "{}",
        String::from_utf8_lossy(&reflog.stdout)
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#settlement
fn publication_accepts_a_rebase_onto_the_launch_ref() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let lane_base = child_of(&fixture, fixture.base, "lane start")?;
    let integration = child_of(&fixture, fixture.base, "integration moved on")?;
    let rebased = child_of(&fixture, integration, "rebased lane")?;
    update_ref(&fixture, "refs/heads/lane", lane_base)?;
    update_ref(&fixture, "refs/heads/integration", integration)?;
    let ancestor = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: lane_base,
            launch_ref: Some("integration"),
            head: rebased,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?
    .ancestor;
    assert_eq!(
        ancestor,
        super::Ancestor::Known {
            reference: "integration".into(),
            oid: integration
        }
    );
    // Without the launch ref the same tip is unrooted: the refuse setting
    // stops it, while the default warns and publishes it with recovery for
    // displaced work.
    update_ref(&fixture, "refs/heads/lane", lane_base)?;
    let refuse = LaneHistory {
        unrooted_tip: provenant_config::Setting {
            value: provenant_config::HistoryEffect::Refuse,
            source: provenant_records::Layer::Project,
        },
        ..LaneHistory::default()
    };
    let refusal = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: lane_base,
            launch_ref: None,
            head: rebased,
            attempt: fixture.import_attempt,
            history: refuse,
        },
    );
    assert!(matches!(
        refusal,
        Err(crate::RunError::LaneTipUnrooted(ref cause))
            if cause.tip == rebased && cause.base == lane_base && cause.launch_ref.is_none()
    ));
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        lane_base
    );
    let ancestor = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: lane_base,
            launch_ref: None,
            head: rebased,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?
    .ancestor;
    assert_eq!(ancestor, super::Ancestor::Unrooted);
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        rebased
    );
    Ok(())
}

#[test]
fn an_unrooted_ancestor_has_a_warning_to_record_that_matches_stderr() -> TestResult {
    let base = GitOid::Sha1([1; 20]);
    let head = GitOid::Sha1([2; 20]);
    let warning = super::Ancestor::Unrooted
        .warning("refs/heads/lane", base, head)
        .ok_or("an unrooted publication must have a warning to record")?;
    // The writer writes publication-ancestor.json exactly when warning() is
    // Some, so the record now names the unrooted head instead of laundering it
    // into the host branch a merge added as a parent.
    assert!(warning.contains("no known ancestor"), "{warning}");
    assert!(warning.contains(&base.to_string()), "{warning}");
    assert!(warning.contains(&head.to_string()), "{warning}");
    assert!(warning.contains("refs/heads/lane"), "{warning}");
    assert_eq!(
        super::Ancestor::LaunchBase.warning("refs/heads/lane", base, head),
        None
    );
    Ok(())
}

#[test]
fn publication_from_the_launch_base_reports_no_ancestor_warning() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let tip = child_of(&fixture, fixture.base, "lane work")?;
    let ancestor = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: fixture.base,
            launch_ref: None,
            head: tip,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?
    .ancestor;
    assert_eq!(ancestor, super::Ancestor::LaunchBase);
    assert_eq!(ancestor.warning("refs/heads/lane", fixture.base, tip), None);
    Ok(())
}

#[test]
fn publication_accepts_a_rebase_onto_the_current_origin_default() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let tree = oid(git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["rev-parse", &format!("{}^{{tree}}", fixture.base)],
    )?)?;
    let commit = |parent: GitOid, message: &str| -> TestResult<GitOid> {
        oid(git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &[
                "commit-tree",
                &tree.to_string(),
                "-p",
                &parent.to_string(),
                "-m",
                message,
            ],
        )?)
    };
    let lane_base = commit(fixture.base, "lane start")?;
    let origin = commit(fixture.base, "origin update")?;
    let rebased = commit(origin, "rebased lane")?;
    for (reference, value) in [
        ("refs/heads/lane", lane_base),
        ("refs/remotes/origin/main", origin),
    ] {
        git(
            &fixture.git,
            &fixture.home,
            &fixture.project,
            None,
            &["update-ref", reference, &value.to_string()],
        )?;
    }
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;
    publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: lane_base,
            launch_ref: None,
            head: rebased,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )?;
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        rebased
    );
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#settlement
fn a_force_pushed_rebase_publishes_its_tip_but_a_host_commit_still_refuses() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    // The lane launched at a branch containing pre-existing work.
    let stale_tree = tree_with(&fixture, &[("file", "pre-rebase lane\n")])?;
    let stale = commit_of(
        &fixture,
        stale_tree,
        Some(fixture.base),
        "pre-rebase lane head",
    )?;
    // origin/main moved on; the lane rebased onto it and force-pushed its branch.
    let moved = child_of(&fixture, fixture.base, "origin/main moved")?;
    let rebased_tree = tree_with(&fixture, &[("file", "rebased lane\n")])?;
    let rebased = commit_of(&fixture, rebased_tree, Some(moved), "rebased lane head")?;
    update_ref(&fixture, "refs/heads/lane", stale)?;
    let remote = fixture.root.join("remote.git");
    git(
        &fixture.git,
        &fixture.home,
        &fixture.root,
        None,
        &[
            "clone",
            "--bare",
            fixture.project.to_str().ok_or("project path")?,
            remote.to_str().ok_or("remote path")?,
        ],
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &[
            "remote",
            "add",
            "origin",
            remote.to_str().ok_or("remote path")?,
        ],
    )?;
    update_ref(&fixture, "refs/remotes/origin/lane", stale)?;
    let (_attempt, scratch) = fixture.prepare_attempt(fixture.import_attempt, stale)?;
    fixture.git_attempt(
        &scratch,
        &[
            "push",
            "--force",
            "origin",
            &format!("{rebased}:refs/heads/lane"),
        ],
    )?;
    assert_eq!(
        oid(git(
            &fixture.git,
            &fixture.home,
            &remote,
            None,
            &["rev-parse", "refs/heads/lane"]
        )?)?,
        rebased
    );
    assert_eq!(
        super::resolve_ref(
            &fixture.git,
            fixture.worktree.repo(),
            "refs/remotes/origin/lane"
        )?,
        stale,
        "a private push must not refresh the host's tracking ref"
    );

    // The unchanged launch tip belongs to the lane, regardless of the host
    // tracking ref, so publication replaces it and warns.
    let (result, warnings) = provenant_records::warning::capture(|| {
        publish_plain(
            &fixture.git,
            fixture.worktree.repo(),
            super::BranchPublication {
                branch: "refs/heads/lane",
                base: stale,
                launch_ref: None,
                head: rebased,
                attempt: fixture.import_attempt,
                history: LaneHistory::default(),
            },
        )
    });
    let published = result?;
    assert_eq!(published.tip, rebased);
    assert_eq!(published.previous, stale);
    assert!(
        !published.merged,
        "a rewritten tip is published directly, not merged"
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        rebased
    );
    assert_eq!(
        super::resolve_ref(
            &fixture.git,
            fixture.worktree.repo(),
            &format!("refs/provenant/recovery/{stale}")
        )?,
        stale,
        "the displaced tip is retained for host recovery"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("rewritten")
                && warning.message.contains(&rebased.to_string())),
        "publication must warn that history was rewritten: {warnings:?}"
    );

    update_ref(&fixture, "refs/heads/lane", stale)?;
    let refuse = LaneHistory {
        rebase: provenant_config::Setting {
            value: provenant_config::Rebase::Refuse,
            source: provenant_records::Layer::Project,
        },
        ..LaneHistory::default()
    };
    let error = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: stale,
            launch_ref: None,
            head: rebased,
            attempt: fixture.import_attempt,
            history: refuse,
        },
    )
    .expect_err("refuse retains even an unchanged launch tip");
    assert!(matches!(error, crate::RunError::PublicationDiverged { .. }));
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        stale
    );

    // A matching tracking ref does not authorise replacing a host commit.
    let host_tree = tree_with(&fixture, &[("file", "host during lane\n")])?;
    let host = commit_of(&fixture, host_tree, Some(stale), "host commit during lane")?;
    update_ref(&fixture, "refs/heads/lane", host)?;
    update_ref(&fixture, "refs/remotes/origin/lane", rebased)?;
    let refused = publish_plain(
        &fixture.git,
        fixture.worktree.repo(),
        super::BranchPublication {
            branch: "refs/heads/lane",
            base: stale,
            launch_ref: None,
            head: rebased,
            attempt: fixture.import_attempt,
            history: LaneHistory::default(),
        },
    )
    .expect_err("a host commit made during the lane must still refuse");
    assert!(
        matches!(refused, crate::RunError::PublicationConflict { .. }),
        "{refused:?}"
    );
    assert_eq!(
        super::resolve_ref(&fixture.git, fixture.worktree.repo(), "refs/heads/lane")?,
        host
    );
    Ok(())
}

#[test]
fn import_sweeps_only_aged_quarantine_and_staging_directories() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let common = fixture.project.join(".git");
    let old_quarantine = common.join("objects/incoming-stale");
    let old_stage = common.join("tmp-provenant-import-stale");
    let legacy_stage = common.join(".provenant-staging.old");
    let fresh_quarantine = common.join("objects/incoming-active");
    let fresh_stage = common.join("tmp-provenant-import-active");
    let unrelated = common.join("tmp-unrelated");
    let old = std::time::SystemTime::now() - Duration::from_secs(48 * 60 * 60);
    for path in [
        &old_quarantine,
        &old_stage,
        &legacy_stage,
        &fresh_quarantine,
        &fresh_stage,
        &unrelated,
    ] {
        fs::create_dir(path)?;
    }
    for path in [&old_quarantine, &old_stage, &legacy_stage, &unrelated] {
        fs::File::open(path)?.set_times(fs::FileTimes::new().set_modified(old))?;
    }
    fixture.import()?;
    for path in [&old_quarantine, &old_stage, &legacy_stage] {
        assert!(!path.exists(), "{}", path.display());
    }
    for path in [&fresh_quarantine, &fresh_stage, &unrelated] {
        assert!(path.exists(), "{}", path.display());
    }
    Ok(())
}

#[test]
fn read_only_preparation_materialises_split_index() -> TestResult {
    for format in ["sha1", "sha256"] {
        let mut fixture = Fixture::new(format)?;
        fs::write(fixture.lane.join("staged"), "staged content")?;
        git(
            &fixture.git,
            &fixture.home,
            &fixture.lane,
            None,
            &["add", "staged"],
        )?;
        git(
            &fixture.git,
            &fixture.home,
            &fixture.lane,
            None,
            &["update-index", "--split-index"],
        )?;
        let runtime = UtilityRuntime::new(&fixture.git, &fixture.home, &fixture.state)?;
        let repo = runtime.open_read_repo(
            &SystemExecutor::new(1)?,
            &fixture.lane,
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        )?;
        let host_index = fs::read(repo.private_git_dir().join("index"))?;
        let scratch = fixture.root.join("reader-split");
        fs::create_dir(&scratch)?;
        super::prepare_read_only(&fixture.git, &repo, &scratch, None, Some(fixture.base))?;
        fixture.source = scratch.join("git-objects");
        let status = fixture.git_overlay(&scratch, &["status", "--porcelain"])?;
        assert!(
            String::from_utf8(status.stdout)?.contains("A  staged"),
            "{format}"
        );
        let shared = fixture.git_overlay(&scratch, &["rev-parse", "--shared-index-path"])?;
        assert!(
            String::from_utf8(shared.stdout)?.trim().is_empty(),
            "{format}"
        );
        assert_eq!(fs::read(repo.private_git_dir().join("index"))?, host_index);
    }
    Ok(())
}

#[test]
fn read_only_private_git_fetches_without_changing_linked_checkout() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let remote = fixture.root.join("remote");
    git(
        &fixture.git,
        &fixture.home,
        &fixture.root,
        None,
        &[
            "clone",
            "-q",
            "--no-local",
            fixture.project.to_str().ok_or("project")?,
            remote.to_str().ok_or("remote")?,
        ],
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &fixture.project,
        None,
        &["remote", "add", "origin", remote.to_str().ok_or("remote")?],
    )?;
    fs::write(remote.join("upstream"), "remote-only content\n")?;
    git(
        &fixture.git,
        &fixture.home,
        &remote,
        None,
        &["add", "upstream"],
    )?;
    git(
        &fixture.git,
        &fixture.home,
        &remote,
        None,
        &["commit", "-qm", "upstream"],
    )?;
    let remote_head = oid(git(
        &fixture.git,
        &fixture.home,
        &remote,
        None,
        &["rev-parse", "HEAD"],
    )?)?;
    let runtime = UtilityRuntime::new(&fixture.git, &fixture.home, &fixture.state)?;
    let executor = SystemExecutor::new(1)?;
    let repo = runtime.open_read_repo(
        &executor,
        &fixture.lane,
        UtilityBudget::bounded(Duration::from_secs(10))?,
        &CancelToken::new(),
    )?;
    fn files(root: &Path) -> TestResult<Vec<(PathBuf, Vec<u8>)>> {
        fn walk(root: &Path, path: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> TestResult {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    walk(root, &path, out)?;
                } else {
                    out.push((path.strip_prefix(root)?.to_owned(), fs::read(&path)?));
                }
            }
            Ok(())
        }
        let mut out = Vec::new();
        walk(root, root, &mut out)?;
        out.sort();
        Ok(out)
    }
    let host_objects = files(&fixture.common_objects())?;
    let host_refs = files(&repo.common_git_dir().join("refs"))?;
    let host_config = fs::read(repo.common_git_dir().join("config"))?;
    let host_head = fs::read(repo.private_git_dir().join("HEAD"))?;
    let host_index = fs::read(repo.private_git_dir().join("index"))?;
    let host_ref = fs::read(repo.common_git_dir().join("refs/heads/lane"))?;
    let checkout = fs::read(fixture.lane.join("file"))?;
    let scratch = fixture.root.join("reader-scratch");
    fs::create_dir(&scratch)?;
    super::prepare_read_only(&fixture.git, &repo, &scratch, None, Some(fixture.base))?;
    fixture.source = scratch.join("git-objects");
    fixture.git_overlay(
        &scratch,
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    )?;
    assert_eq!(
        oid(fixture.git_overlay(&scratch, &["rev-parse", "FETCH_HEAD"])?)?,
        remote_head
    );
    assert_eq!(
        oid(fixture.git_overlay(&scratch, &["rev-parse", "refs/remotes/origin/main"])?)?,
        remote_head
    );
    assert_eq!(
        oid(fixture.git_overlay(&scratch, &["rev-parse", "HEAD"])?)?,
        fixture.base
    );
    fixture.git_overlay(&scratch, &["cat-file", "-e", &remote_head.to_string()])?;
    assert!(!object_path(&fixture.common_objects(), remote_head).exists());
    assert_eq!(files(&fixture.common_objects())?, host_objects);
    assert_eq!(files(&repo.common_git_dir().join("refs"))?, host_refs);
    assert_eq!(fs::read(repo.common_git_dir().join("config"))?, host_config);
    assert_eq!(fs::read(repo.private_git_dir().join("HEAD"))?, host_head);
    assert_eq!(fs::read(repo.private_git_dir().join("index"))?, host_index);
    assert_eq!(
        fs::read(repo.common_git_dir().join("refs/heads/lane"))?,
        host_ref
    );
    assert_eq!(fs::read(fixture.lane.join("file"))?, checkout);
    Ok(())
}

#[test]
// Spec: docs/specs/run-launch.md#admission-and-custody
fn host_git_uses_the_pinned_attempt_common_directory() -> TestResult {
    let fixture = Fixture::new("sha1")?;
    let (_, scratch) = fixture.prepare_attempt(AttemptId::from_bytes([9; 16]), fixture.base)?;
    let common = scratch.join("git-common");
    let rogue = fixture.root.join("rogue-dir");
    fs::create_dir_all(&rogue)?;
    fs::write(common.join("commondir"), format!("{}\n", rogue.display()))?;

    let stdout = super::execute_bounded(
        &fixture.git,
        &common,
        fixture.worktree.repo().root_path(),
        &super::args(&["rev-parse", "--git-common-dir"]),
        None,
        super::Execution {
            common_directory: Some(&common),
            ..Default::default()
        },
    )?;
    let common_reported = std::str::from_utf8(&stdout)?.trim();
    assert_ne!(
        common_reported,
        rogue.to_str().ok_or("rogue path is not UTF-8")?
    );
    assert_eq!(
        Path::new(common_reported).canonicalize()?,
        common.canonicalize()?
    );
    Ok(())
}

/// A directory that stands in for Git's exec path. Every Git run it starts
/// counts its depth in the environment, logs its arguments, and stops at
/// depth 6 or after 200 runs, so a tool that fetches without end still ends.
fn bounded_exec_path(fixture: &Fixture, name: &str) -> TestResult<PathBuf> {
    let exec = fixture.root.join(format!("bounded-exec-{name}"));
    fs::create_dir(&exec)?;
    let real = git(
        &fixture.git,
        &fixture.home,
        &fixture.root,
        None,
        &["--exec-path"],
    )?;
    for entry in fs::read_dir(String::from_utf8(real.stdout)?.trim())? {
        let entry = entry?;
        if entry.file_name() != "git" {
            symlink(entry.path(), exec.join(entry.file_name()))?;
        }
    }
    let script = exec.join("git");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             d=${{LAZY_DEPTH:-0}}; d=$((d+1)); LAZY_DEPTH=$d; export LAZY_DEPTH\n\
             echo \"$d $*\" >> \"$LAZY_LOG\"\n\
             [ \"$d\" -le 6 ] && [ \"$(wc -l < \"$LAZY_LOG\")\" -le 200 ] || exit 97\n\
             GIT_EXEC_PATH='{}'; export GIT_EXEC_PATH\n\
             exec '{}' \"$@\"\n",
            exec.display(),
            fixture.git.display()
        ),
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    Ok(exec)
}

/// Longest any Git command of the borrower tests may run.
const BORROWER_GIT_LIMIT: Duration = Duration::from_secs(30);

/// Run `program` as Git under `BORROWER_GIT_LIMIT`, in its own process group
/// so a timeout ends its children too. `extra` replaces or adds environment.
fn bounded_git(
    fixture: &Fixture,
    program: &Path,
    cwd: &Path,
    extra: &[(&str, &Path)],
    args: &[&str],
) -> TestResult<ExecOutcome> {
    let mut argv = vec![
        program.as_os_str().to_owned(),
        "-c".into(),
        "gc.auto=0".into(),
        "-c".into(),
        "maintenance.auto=false".into(),
    ];
    argv.extend(args.iter().map(OsString::from));
    let mut env: Vec<(OsString, OsString)> = provenant_os::fixture::fixture_git_settings().into();
    env.push(("PATH".into(), "/usr/bin:/bin".into()));
    env.push(("HOME".into(), fixture.home.clone().into()));
    env.retain(|(key, _)| !extra.iter().any(|(name, _)| key == OsStr::new(name)));
    env.extend(
        extra
            .iter()
            .map(|(key, value)| (OsString::from(key), value.as_os_str().to_owned())),
    );
    let mut options = ExecOptions::new(&argv, cwd, BORROWER_GIT_LIMIT);
    options.env = Some(&env);
    options.process_group = true;
    let outcome = SystemExecutor::new(1)?.execute(options)?;
    assert!(
        !outcome.timed_out,
        "Git {args:?} outran {BORROWER_GIT_LIMIT:?}"
    );
    Ok(outcome)
}

/// `bounded_git` that must succeed; returns its standard output.
fn bounded_git_ok(fixture: &Fixture, cwd: &Path, args: &[&str]) -> TestResult<Vec<u8>> {
    let outcome = bounded_git(fixture, &fixture.git, cwd, &[], args)?;
    if outcome.termination != Termination::Exit(0) {
        return Err(format!(
            "Git {args:?} failed: {}",
            String::from_utf8_lossy(&outcome.stderr.bytes)
        )
        .into());
    }
    Ok(outcome.stdout.bytes)
}

/// Fetch from a promisor remote into a partial clone that borrows `common`'s
/// objects as an alternate, as a lane's tool may. Returns the exit status and
/// how many lazy fetches Git started, which a missing object makes it repeat.
fn borrowing_fetch(fixture: &Fixture, name: &str, common: &Path) -> TestResult<(bool, usize)> {
    let remote = fixture.root.join(format!("remote-{name}"));
    fs::create_dir(&remote)?;
    let remote_git = |args: &[&str]| bounded_git_ok(fixture, &remote, args);
    remote_git(&["init", "-q", "-b", "master"])?;
    for (key, value) in [
        ("uploadpack.allowFilter", "true"),
        ("uploadpack.allowAnySHA1InWant", "true"),
    ] {
        remote_git(&["config", key, value])?;
    }
    fs::write(remote.join("file"), "remote\n")?;
    remote_git(&["add", "file"])?;
    remote_git(&["commit", "-qm", "remote"])?;
    let want = String::from_utf8(remote_git(&["rev-parse", "HEAD"])?)?
        .trim()
        .to_owned();
    let borrower = fixture.root.join(format!("borrower-{name}"));
    bounded_git_ok(
        fixture,
        &fixture.root,
        &[
            "init",
            "-q",
            "--bare",
            borrower.to_str().ok_or("path is not UTF-8")?,
        ],
    )?;
    fs::write(
        borrower.join("objects/info/alternates"),
        format!("{}\n", common.join("objects").display()),
    )?;
    let borrower_git = |args: &[&str]| bounded_git_ok(fixture, &borrower, args);
    borrower_git(&[
        "remote",
        "add",
        "origin",
        remote.to_str().ok_or("path is not UTF-8")?,
    ])?;
    for (key, value) in [
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", "blob:none"),
    ] {
        borrower_git(&["config", key, value])?;
    }
    let exec = bounded_exec_path(fixture, name)?;
    let log = fixture.root.join(format!("{name}.log"));
    fs::write(&log, "")?;
    let path = PathBuf::from(format!("{}:/usr/bin:/bin", exec.display()));
    let outcome = bounded_git(
        fixture,
        &exec.join("git"),
        &borrower,
        &[
            ("PATH", &path),
            ("GIT_EXEC_PATH", &exec),
            ("LAZY_LOG", &log),
        ],
        &["fetch", "--no-tags", "--filter=blob:none", "origin", &want],
    )?;
    let lazy = fs::read_to_string(&log)?
        .lines()
        .filter(|line| line.contains("negotiationAlgorithm=noop"))
        .count();
    Ok((outcome.termination == Termination::Exit(0), lazy))
}

#[test]
fn a_tool_borrowing_the_common_directory_finds_every_object_its_refs_name() -> TestResult {
    let mut fixture = Fixture::new("sha1")?;
    let (_attempt, scratch) = fixture.overlay()?;
    let common = scratch.join("git-common");
    // The lane's commit is in git-objects only, and its ref is in git-common.
    assert!(object_path(&scratch.join("git-objects"), fixture.head).is_file());
    assert!(!object_path(&common.join("objects"), fixture.head).exists());
    let (ok, lazy) = borrowing_fetch(&fixture, "pointed", &common)?;
    assert_eq!(lazy, 0, "a borrower fetched lazily for the lane's commit");
    assert!(ok);
    // Without the pointer, as views of 2.12.8 and earlier are, the same
    // borrower cannot find it and fetches lazily until the bound stops it.
    fs::remove_dir_all(common.join("objects/info"))?;
    let (_, lazy) = borrowing_fetch(&fixture, "bare", &common)?;
    assert!(lazy > 0, "the control no longer reproduces the loop");
    Ok(())
}

#[test]
fn the_pointer_is_found_by_git_when_the_scratch_path_needs_quoting() -> TestResult {
    // A quote, a backslash, a space and a non-ASCII name in the path: the
    // pointer must be quoted for Git, which reads it itself here.
    let mut fixture = Fixture::in_state("sha1", "sta\"te \\ \u{e9}")?;
    let (_attempt, scratch) = fixture.overlay()?;
    let common = scratch.join("git-common");
    let pointer = fs::read_to_string(common.join("objects/info/alternates"))?;
    assert!(
        pointer.starts_with('"'),
        "the pointer is not quoted: {pointer}"
    );
    let kind = bounded_git_ok(
        &fixture,
        &fixture.root,
        &[
            "--git-dir",
            common.to_str().ok_or("path is not UTF-8")?,
            "cat-file",
            "-t",
            &fixture.head.to_string(),
        ],
    );
    // The lane's commit is in git-objects only; with its object directory left
    // to the common directory, Git reaches it through the pointer alone.
    assert_eq!(String::from_utf8(kind?)?.trim(), "commit");
    let (ok, lazy) = borrowing_fetch(&fixture, "quoted", &common)?;
    assert_eq!(
        lazy, 0,
        "a borrower fetched lazily through a quoted pointer"
    );
    assert!(ok);
    Ok(())
}

#[test]
fn remote_containing_names_only_remote_refs_that_carry_the_head() -> TestResult {
    let temp = tempfile::tempdir()?;
    let executable =
        provenant_os::git::git_executable().ok_or("Git is unavailable for this fixture")?;
    let repo = temp.path();
    let run = |args: &[&str]| git(&executable, repo, repo, None, args);
    run(&["init", "-q", "-b", "main"])?;
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@e",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "base",
    ])?;
    let base = oid(run(&["rev-parse", "HEAD"])?)?;
    run(&["update-ref", "refs/remotes/origin/main", &base.to_string()])?;
    run(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ])?;
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@e",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "unpushed",
    ])?;
    let head = oid(run(&["rev-parse", "HEAD"])?)?;
    let common = repo.join(".git");

    // A remote at the head's parent does not carry the unpushed head.
    assert_eq!(super::remote_containing(&common, head, None)?, None);
    assert_eq!(
        super::remote_containing(&common, base, None)?.as_deref(),
        Some("refs/remotes/origin/main")
    );
    Ok(())
}
