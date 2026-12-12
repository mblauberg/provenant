//! Provenant-only provider customisation and writer publishing setup.
mod pr_policy;
#[cfg(test)]
mod pr_policy_tests;
mod shell_startup;

use self::pr_policy::pr_policy_guard;
use crate::launch::{exact, subtree};
use crate::{ProviderError, SetupStep};
use provenant_confinement::permissions::ProviderProfileSpec;
use provenant_core::{AttemptId, RUN_STATE_DIRECTORY_ENV, STATE_DIRECTORY_ENV, consumer_env};
use provenant_os::shell::{quote, quote_os};
use provenant_records::policy::{Facts, Policy};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(crate) struct GitWrapper {
    pub(crate) scrub: bool,
    pub(crate) identity_config: Option<PathBuf>,
    /// Pinned Provenant executable used for the typed hooks-path read.
    pub(crate) hooks_path_reader: Option<PathBuf>,
    include: Option<String>,
    git: Option<PathBuf>,
    pub(crate) bound: Option<BoundGit>,
}

impl GitWrapper {
    pub(crate) fn with_hooks_path_reader(reader: PathBuf) -> Self {
        Self {
            hooks_path_reader: Some(reader),
            ..Default::default()
        }
    }
}

/// The writer's private repository binding. It is never exported into the
/// lane's ambient environment: a `git` run in an unrelated directory (a test
/// fixture's temporary repository) must act on that directory. The wrapper
/// applies it only to Git run in `worktree`.
pub(crate) struct BoundGit {
    pub(crate) worktree: PathBuf,
    /// Git selectors and the lane's commit identity.
    pub(crate) env: Vec<(OsString, OsString)>,
}

impl crate::LaunchSpec {
    pub(crate) fn write_git_wrapper(
        &mut self,
        bin: &Path,
        git: &Path,
    ) -> Result<(), ProviderError> {
        if self
            .git_wrapper
            .git
            .as_deref()
            .is_some_and(|selected| selected != git)
        {
            return Err(self.policy.boundary_error(
                "LANE_GIT_WRAPPER_AUTHORITY",
                Facts::violation("the configured Git wrapper selected a different executable"),
                ProviderError::InvalidPath,
            ));
        }
        self.git_wrapper.git = Some(git.to_owned());
        install_git(
            bin,
            git,
            &mut self.env,
            &mut self.setup,
            &self.git_wrapper,
            true,
            &self.policy,
        )
    }
    /// Restore selected environment before the provider starts a shell command.
    pub fn configure_shell(&mut self, scratch: &Path, adapter: &provenant_records::AdapterSpec) {
        let Some((relative, selector)) = adapter.launch.shell_prefix else {
            self.configure_shell_startup(scratch);
            return;
        };
        let path = scratch.join(relative);
        self.setup.push(SetupStep::CreateDir(scratch.join("bin")));
        self.setup.push(SetupStep::WriteExecutable {
            path: path.clone(),
            bytes: claude_shell(&self.env),
        });
        self.env.push((selector.into(), path.into_os_string()));
    }

    /// Configure shell Git after adapter preparation, including shells that
    /// scrub Git environment variables. No credential is read during setup.
    pub fn configure_publishing(
        &mut self,
        scratch: &Path,
        git: &Path,
        gh: &Path,
        home: &Path,
        shim: &GhShim<'_>,
    ) -> Result<(), ProviderError> {
        let text = |path: &Path| -> Result<String, ProviderError> {
            if !path.is_absolute() {
                return Err(ProviderError::InvalidPath);
            }
            let value = path.to_str().ok_or(ProviderError::InvalidPath)?;
            if value.chars().any(char::is_control) {
                return Err(ProviderError::InvalidPath);
            }
            Ok(value.to_owned())
        };
        let git_path = text(git).map_err(|error| {
            self.policy.boundary_error(
                "LANE_LAUNCHSPEC_CONFIGURE_PUBLISHING_AUTHORITY",
                Facts::violation("the selected Git path is not representable for publishing"),
                error,
            )
        })?;
        let gh_path = text(gh).map_err(|error| {
            self.policy.boundary_error(
                "LANE_LAUNCHSPEC_CONFIGURE_PUBLISHING_AUTHORITY",
                Facts::violation(
                    "the selected GitHub CLI path is not representable for publishing",
                ),
                error,
            )
        })?;
        // A host-resolved token needs no persisted gh login. Give gh its own
        // empty configuration directory so linked or unreadable host dotfiles
        // cannot prevent a token-authenticated publishing command.
        let gh_config_root = if self
            .env
            .iter()
            .any(|(key, value)| key == "GH_TOKEN" && !value.is_empty())
        {
            let root = scratch.join("gh-config");
            self.setup.push(SetupStep::CreateDir(root.clone()));
            self.env.retain(|(key, _)| key != "GH_CONFIG_DIR");
            self.env
                .push(("GH_CONFIG_DIR".into(), root.as_os_str().to_owned()));
            root
        } else {
            self.env
                .iter()
                .find(|(key, _)| key == "GH_CONFIG_DIR")
                .map(|(_, value)| PathBuf::from(value))
                .unwrap_or_else(|| home.join(".config/gh"))
        };
        let gh_config = quote(&text(&gh_config_root).map_err(|error| {
            self.policy.boundary_error(
                "LANE_LAUNCHSPEC_CONFIGURE_PUBLISHING_AUTHORITY",
                Facts::violation(
                    "the selected GitHub configuration directory is not representable",
                ),
                error,
            )
        })?);
        let gh = format!("GH_CONFIG_DIR={gh_config} {}", quote(&gh_path));
        let config = scratch.join("publishing.gitconfig");
        let config_text = format!(
            "[credential]\n\thelper =\n\thelper = {}\n\tinteractive = false\n",
            serde_json::to_string(&format!("!{gh} auth git-credential"))
                .map_err(|_| ProviderError::Malformed)?,
        );
        let include = format!(
            "include.path={}",
            text(&config).map_err(|error| {
                self.policy.boundary_error(
                    "LANE_LAUNCHSPEC_CONFIGURE_PUBLISHING_AUTHORITY",
                    Facts::violation(
                        "the private publishing Git configuration path is not representable",
                    ),
                    error,
                )
            })?
        );
        self.git_wrapper.scrub = true;
        self.git_wrapper.include = Some(include);
        self.write_git_wrapper(&scratch.join("bin"), git)?;
        self.setup.extend([
            SetupStep::WriteFile {
                path: config,
                bytes: config_text.into_bytes(),
            },
            SetupStep::WriteExecutable {
                path: scratch.join("bin/gh"),
                bytes: gh_wrapper(
                    &gh_path,
                    Some(&gh_config),
                    &quote(&text(&scratch.join(provenant_config::GH_INVOCATIONS_FILE))?),
                    shim,
                )
                .into_bytes(),
            },
        ]);
        // Cursor and Agy do not use LaneRuntime::grant for Git.
        self.profile
            .spec
            .process_executables
            .push(exact(git_path.as_str()));
        self.profile
            .spec
            .runtime_reads
            .push(exact(git_path.as_str()));
        if let Some(prefix) = Path::new(&git_path).parent().and_then(Path::parent) {
            let core = prefix.join("libexec/git-core");
            if core.is_dir() {
                self.profile.spec.runtime_reads.push(subtree(&core));
                self.profile.spec.tool_exec_roots.push(subtree(core));
            }
        }
        self.profile
            .spec
            .process_executables
            .push(exact(Path::new(&gh_path)));
        self.profile
            .spec
            .runtime_reads
            .push(exact(Path::new(&gh_path)));
        Ok(())
    }

    /// Put the counting `gh` wrapper first on an unsandboxed lane's PATH. The
    /// lane keeps the user's own gh configuration and login, exactly as a CLI
    /// started by hand would; the wrapper only counts, advises and applies the
    /// project's advisory deny list before running the host-selected `gh`.
    /// `gh_config` is the host's resolved gh configuration directory: it is
    /// exported by the wrapper and pinned in the lane environment, so an
    /// adapter's private `XDG_CONFIG_HOME` cannot hide the host login.
    pub fn configure_gh_shim(
        &mut self,
        scratch: &Path,
        gh: &Path,
        gh_config: &Path,
        shim: &GhShim<'_>,
    ) -> Result<(), ProviderError> {
        let text = |path: &Path| -> Result<String, ProviderError> {
            let value = path.to_str().ok_or(ProviderError::InvalidPath)?;
            if !path.is_absolute() || value.chars().any(char::is_control) {
                return Err(ProviderError::InvalidPath);
            }
            Ok(value.to_owned())
        };
        let gh_path = text(gh)?;
        let gh_config_text = text(gh_config)?;
        let counter = quote(&text(&scratch.join(provenant_config::GH_INVOCATIONS_FILE))?);
        let bin = scratch.join("bin");
        let path_index = self
            .env
            .iter()
            .position(|(key, _)| key == "PATH")
            .ok_or(ProviderError::InvalidPath)?;
        let path = &self.env[path_index].1;
        let next_path = if std::env::split_paths(path).next().as_deref() == Some(bin.as_path()) {
            path.clone()
        } else {
            std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(path)))
                .map_err(|_| ProviderError::InvalidPath)?
        };
        let create = SetupStep::CreateDir(bin.clone());
        if !self.setup.contains(&create) {
            self.setup.push(create);
        }
        let wrapper = bin.join("gh");
        self.setup.retain(
            |step| !matches!(step, SetupStep::WriteExecutable { path, .. } if path == &wrapper),
        );
        self.setup.push(SetupStep::WriteExecutable {
            path: wrapper,
            bytes: gh_wrapper(&gh_path, Some(&quote(&gh_config_text)), &counter, shim).into_bytes(),
        });
        self.env[path_index].1 = next_path;
        self.env.retain(|(key, _)| key != "GH_CONFIG_DIR");
        self.env
            .push(("GH_CONFIG_DIR".into(), gh_config.as_os_str().to_owned()));
        Ok(())
    }
}

/// What the lane's `gh` wrapper does besides running the host-selected `gh`.
/// Every part is advisory: the lane can run the real `gh` path or another
/// API client directly, so the wrapper paces and informs, it does not bound.
pub struct GhShim<'a> {
    /// The project's advisory deny lists.
    pub policy: &'a provenant_config::GithubPolicy,
    /// Invocations after which, and at each multiple of which, the wrapper
    /// prints one warning. 0 counts without warning.
    pub budget: u64,
    /// Where the budget came from, shown in the warning.
    pub budget_source: &'a str,
    /// A workflow in this repository runs on pull request label events, so a
    /// label change starts CI: say so when a command changes labels.
    pub label_ci_warning: bool,
    /// The lane's pull-request policy, enforced before the wrapper forwards a
    /// command. The resolver supplies it from `lanes.pr`.
    pub pr_policy: provenant_config::PrPolicy,
    /// The layer that set `lanes.pr`, named in a refusal.
    pub pr_source: &'a str,
}

impl Default for GhShim<'static> {
    /// No deny list, the default budget, no label advisory.
    fn default() -> Self {
        static NO_POLICY: provenant_config::GithubPolicy = provenant_config::GithubPolicy {
            deny_verbs: Vec::new(),
            deny_labels: Vec::new(),
            extra: std::collections::BTreeMap::new(),
        };
        Self {
            policy: &NO_POLICY,
            budget: provenant_config::DEFAULT_GH_BUDGET,
            budget_source: "default",
            label_ci_warning: false,
            pr_policy: provenant_config::PrPolicy::default(),
            pr_source: "default",
        }
    }
}

/// The helper directory the host's `git` reports for itself. Apple's
/// `/usr/bin/git` is a shim that finds it through the active developer
/// directory, which a confined lane cannot consult, so the launcher pins it.
/// `None` when Git cannot say, in which case Git resolves it as before.
///
/// The path is returned canonical: confinement anchors grants at real
/// directories and refuses a spelling that crosses a symlink (Homebrew's
/// `/opt/homebrew/opt/git` is one), while the sandbox resolves links before
/// matching. The wrapper pins this same spelling, so what Git is told to run
/// is exactly what the profile grants. `None` when the path cannot be
/// resolved or represented in the profile.
pub(crate) fn host_exec_path(git: &Path) -> Option<PathBuf> {
    resolve_exec_path(&probe_exec_path(git)?)
}

/// Canonical, profile-representable form of a probed exec path.
pub(crate) fn resolve_exec_path(raw: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(raw).ok()?;
    provenant_confinement::permissions::profile_path_representable(&canonical).then_some(canonical)
}

/// Apple's Git shim reports helpers under `<developer>/usr/libexec/git-core`.
/// Resolve the sibling Git binary from that reported path so a lane does not
/// need to consult the host's active developer-directory selector.
pub(crate) fn developer_git_for_exec_path(raw: &Path) -> Option<PathBuf> {
    let core = resolve_exec_path(raw)?;
    let libexec = core.parent()?;
    let usr = libexec.parent()?;
    if core.file_name()? != "git-core"
        || libexec.file_name()? != "libexec"
        || usr.file_name()? != "usr"
    {
        return None;
    }
    let git = std::fs::canonicalize(usr.join("bin/git")).ok()?;
    (git.is_file() && provenant_confinement::permissions::profile_path_representable(&git))
        .then_some(git)
}

/// The exec path as Git reports it, before any resolution.
pub(crate) fn probe_exec_path(git: &Path) -> Option<PathBuf> {
    let executor = provenant_os::exec::SystemExecutor::new(1).ok()?;
    let cwd = std::env::current_dir().ok()?;
    let env: Vec<_> = std::env::vars_os().collect();
    probe_host_exec_path(&executor, git, &cwd, &env)
}

fn probe_host_exec_path(
    executor: &dyn provenant_os::exec::Executor,
    git: &Path,
    cwd: &Path,
    env: &[(OsString, OsString)],
) -> Option<PathBuf> {
    use provenant_os::exec::{ExecOptions, StreamPolicy, Termination};
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    let env: Vec<_> = env
        .iter()
        .filter(|(key, _)| key != "GIT_EXEC_PATH")
        .cloned()
        .collect();
    let argv = [git.as_os_str().to_owned(), "--exec-path".into()];
    let mut options = ExecOptions::new(&argv, cwd, Duration::from_secs(4));
    options.env = Some(&env);
    options.stdout = StreamPolicy::Capture { limit: 16 * 1024 };
    options.stderr = StreamPolicy::Capture { limit: 16 * 1024 };
    options.stop_on_output_limit = true;
    options.process_group = true;
    options.cleanup_process_group = true;
    let output = executor.execute(options).ok()?;
    if output.termination != Termination::Exit(0)
        || output.timed_out
        || output.cancelled
        || output.drain_truncated
        || output.overflow_stopped
        || output.stdout.truncated
        || output.stdout.read_failed
        || output.stderr.truncated
        || output.stderr.read_failed
    {
        return None;
    }
    let text = output
        .stdout
        .bytes
        .strip_suffix(b"\n")
        .unwrap_or(&output.stdout.bytes);
    let path = Path::new(std::ffi::OsStr::from_bytes(text));
    (path.is_absolute() && path.is_dir() && !text.contains(&0)).then(|| path.to_owned())
}

/// Git configuration that answers a GitHub HTTPS credential request from the
/// lane's own `GH_TOKEN`, read by the helper at run time. The value is never
/// written to the launcher or to any argument.
const TOKEN_HELPER: &str = "!f() { test \"$1\" = get && test -n \"$GH_TOKEN\" && printf 'username=x-access-token\\npassword=%s\\n' \"$GH_TOKEN\"; }; f";

/// Append the lane's own credential helper to the command-scope configuration
/// without discarding the host's entries. The empty `credential.helper` resets
/// the helper list, so the token helper that follows wins for GitHub pushes
/// while the host configuration remains visible to the lane.
pub(crate) fn install_token_config(
    env: &mut Vec<(OsString, OsString)>,
) -> Result<(), ProviderError> {
    let count = match env.iter().find(|(key, _)| key == "GIT_CONFIG_COUNT") {
        Some((_, value)) => value
            .to_str()
            .and_then(|v| v.parse::<usize>().ok())
            .ok_or(ProviderError::Malformed)?,
        None => 0,
    };
    let next = count.checked_add(2).ok_or(ProviderError::Malformed)?;
    env.retain(|(key, _)| key != "GIT_CONFIG_COUNT");
    env.extend([
        ("GIT_CONFIG_COUNT".into(), next.to_string().into()),
        (
            format!("GIT_CONFIG_KEY_{count}").into(),
            "credential.helper".into(),
        ),
        (format!("GIT_CONFIG_VALUE_{count}").into(), "".into()),
        (
            format!("GIT_CONFIG_KEY_{}", count + 1).into(),
            "credential.https://github.com.helper".into(),
        ),
        (
            format!("GIT_CONFIG_VALUE_{}", count + 1).into(),
            TOKEN_HELPER.into(),
        ),
    ]);
    Ok(())
}

pub(crate) fn git_wrapper(git: &Path, options: &GitWrapper) -> Result<Vec<u8>, ProviderError> {
    use std::os::unix::ffi::OsStrExt;
    let git = git.as_os_str().as_bytes();
    if git.contains(&0) {
        return Err(ProviderError::InvalidInvocation(
            "the Git executable contains a NUL byte",
        ));
    }
    let wrapper_error = |detail| {
        Policy::default().boundary_error(
            "LANE_GIT_WRAPPER_AUTHORITY",
            Facts::violation(detail),
            ProviderError::InvalidPath,
        )
    };
    let mut bytes = b"#!/bin/sh\nunset LEFTHOOK\n".to_vec();
    if options.scrub {
        if let Some(bound) = &options.bound {
            let exports = bound_exports(bound).map_err(|_| {
                wrapper_error("the private Git binding cannot be represented in the wrapper")
            })?;
            bytes.extend_from_slice(exports.as_bytes());
        }
        let global = if let Some(config) = &options.identity_config {
            quote_os(config.as_os_str()).map_err(|_| {
                wrapper_error(
                    "the private Git configuration path cannot be represented in the wrapper",
                )
            })?
        } else {
            "'/dev/null'".to_owned()
        };
        bytes.extend_from_slice(
            format!("GIT_CONFIG_GLOBAL={global}\nexport GIT_CONFIG_GLOBAL\n").as_bytes(),
        );
    }
    if let Some(exec_path) = host_exec_path(Path::new(std::ffi::OsStr::from_bytes(git))) {
        let exec_path = exec_path.to_str().ok_or_else(|| {
            wrapper_error("the selected Git exec path cannot be represented in the wrapper")
        })?;
        bytes.extend_from_slice(
            format!("GIT_EXEC_PATH={}\nexport GIT_EXEC_PATH\n", quote(exec_path)).as_bytes(),
        );
    }
    bytes.extend_from_slice(b"_provenant_git_program='");
    for byte in git {
        if *byte == b'\'' {
            bytes.extend_from_slice(b"'\\''");
        } else {
            bytes.push(*byte);
        }
    }
    bytes.push(b'\'');
    bytes.extend_from_slice(b"\n_provenant_git_include=");
    bytes.extend_from_slice(quote(options.include.as_deref().unwrap_or_default()).as_bytes());
    bytes.extend_from_slice(b"\n");
    bytes.extend_from_slice(b"_provenant_git_hooks_path_reader=");
    if let Some(reader) = &options.hooks_path_reader {
        bytes.extend_from_slice(
            quote_os(reader.as_os_str())
                .map_err(|_| ProviderError::InvalidPath)?
                .as_bytes(),
        );
    } else {
        bytes.extend_from_slice(b"''");
    }
    bytes.push(b'\n');
    let helper = quote(&format!(
        "credential.https://github.com.helper={TOKEN_HELPER}"
    ));
    bytes.extend_from_slice(b"_provenant_git_helper=");
    bytes.extend_from_slice(helper.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(
        br#"
_provenant_git_is_hooks_path_config() {
    case "$1" in
        [cC][oO][rR][eE].[hH][oO][oO][kK][sS][pP][aA][tT][hH]|[cC][oO][rR][eE].[hH][oO][oO][kK][sS][pP][aA][tT][hH]=*) return 0 ;;
    esac
    return 1
}

_provenant_git_refuse_hook_bypass() {
    printf '%s\n' 'Warning: Git hook bypass requested; hooks-are-part-of-push applies.' >&2
    printf '%s\n' 'Refusing Git hook bypass; hooks are part of commit and push (rule: hooks-are-part-of-push).' >&2
    exit 2
}

_provenant_git_check_hook_bypass() {
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --) return ;;
            --no-verify) _provenant_git_refuse_hook_bypass ;;
            -c|--config-env)
                shift
                if [ "$#" -gt 0 ] && _provenant_git_is_hooks_path_config "$1"; then
                    _provenant_git_refuse_hook_bypass
                fi ;;
            -c?*)
                _provenant_git_config=${1#-c}
                if _provenant_git_is_hooks_path_config "$_provenant_git_config"; then
                    _provenant_git_refuse_hook_bypass
                fi ;;
            --config-env=*)
                _provenant_git_config=${1#--config-env=}
                if _provenant_git_is_hooks_path_config "$_provenant_git_config"; then
                    _provenant_git_refuse_hook_bypass
                fi ;;
        esac
        # A trailing -c/--config-env has no value to walk past. dash treats a
        # shift past the last argument as a fatal error, which would abort the
        # wrapper and hide the Git command from the lane.
        [ "$#" -gt 0 ] || break
        shift
    done
}

_provenant_git_check_hook_bypass "$@"

_provenant_git_retry_safe() {
    [ "$#" -gt 0 ] || return 1
    _provenant_git_explicit_config=0
    while [ "$#" -gt 0 ]; do
        case "$1" in
            -C|--git-dir|--work-tree|--git-dir=*|--work-tree=*) return 1 ;;
            -c|--config-env)
                _provenant_git_explicit_config=1
                shift
                [ "$#" -gt 0 ] || return 1 ;;
            --config-env=*) _provenant_git_explicit_config=1; shift ;;
            --namespace|--attr-source|--super-prefix)
                shift
                [ "$#" -gt 0 ] || return 1 ;;
            --namespace=*|--attr-source=*|--super-prefix=*|--no-pager|--paginate|--no-replace-objects|--no-optional-locks|--literal-pathspecs)
                shift ;;
            -*) return 1 ;;
            *) break ;;
        esac
    done
    [ "$#" -gt 0 ] || return 1
    _provenant_git_command=$1
    shift
    case "$_provenant_git_command" in
        add)
            while [ "$#" -gt 0 ]; do
                case "$1" in
                    --) return 0 ;;
                    -A|--all|-u|--update|-N|--intent-to-add|-f|--force|--renormalize|--ignore-errors|--refresh|--no-refresh|--sparse|--no-sparse)
                        shift ;;
                    -*) return 1 ;;
                    *) shift ;;
                esac
            done
            return 0 ;;
        commit)
            case "$1" in
                -m|--message)
                    shift
                    [ "$#" -gt 0 ] || return 1
                    shift ;;
                -m?*|--message=*) shift ;;
                *) return 1 ;;
            esac
            if [ "$#" -gt 0 ]; then
                [ "$1" = "--" ] || return 1
            fi
            [ "$_provenant_git_explicit_config" -eq 0 ] || return 1
            if _provenant_git_has_hooks pre-commit prepare-commit-msg commit-msg post-commit post-rewrite reference-transaction; then return 1; fi
            return 0 ;;
        update-ref)
            [ "$#" -ge 2 ] || return 1
            while [ "$#" -gt 0 ]; do
                case "$1" in -*) return 1 ;; esac
                shift
            done
            [ "$_provenant_git_explicit_config" -eq 0 ] || return 1
            if _provenant_git_has_hooks reference-transaction; then return 1; fi
            return 0 ;;
        *) return 1 ;;
    esac
}

_provenant_git_has_hooks() {
    [ -n "$_provenant_git_hooks_path_reader" ] || return 0
    _provenant_git_hooks=$(PROVENANT_GIT="$_provenant_git_program" "$_provenant_git_hooks_path_reader" --__provenant_internal_git_hooks_path "$_provenant_git_include" 2>/dev/null)
    _provenant_git_hooks_status=$?
    case "$_provenant_git_hooks_status" in
        0) ;;
        1) [ -z "$_provenant_git_hooks" ] || return 0 ;;
        *) return 0 ;;
    esac
    if [ -n "$_provenant_git_hooks" ]; then
        [ "$_provenant_git_hooks" = "/dev/null" ] && return 1
        return 0
    fi
    _provenant_git_hooks=$("$_provenant_git_program" rev-parse --git-path hooks 2>/dev/null) || return 0
    case "$_provenant_git_hooks" in
        /*) ;;
        *) _provenant_git_cwd=$(pwd -P) || return 0
           _provenant_git_hooks=$_provenant_git_cwd/$_provenant_git_hooks ;;
    esac
    for _provenant_git_hook in "$@"; do
        [ ! -x "$_provenant_git_hooks/$_provenant_git_hook" ] || return 0
    done
    return 1
}

_provenant_git_retryable_lock() {
    [ -s "$_provenant_git_tmp/stderr" ] || return 1
    _provenant_git_lock_marker="Unable to create '"
    _provenant_git_lock_found=0
    while IFS= read -r _provenant_git_line || [ -n "$_provenant_git_line" ]; do
        case "$_provenant_git_command:$_provenant_git_line" in
            add:*|commit:*)
                case "$_provenant_git_line" in
                    "fatal: Unable to create '"*".lock': File exists.") ;;
                    ""|"Another git process seems to be running in this repository, e.g."|"Another git process seems to be running in this repository, or the lock file may be stale"|"an editor opened by 'git commit'. Please make sure all processes"|"are terminated then try again. If it still fails, a git process"|"may have crashed in this repository earlier:"|"remove the file manually to continue.") continue ;;
                    *) return 1 ;;
                esac ;;
            update-ref:*)
                case "$_provenant_git_line" in
                    "fatal: update_ref failed for ref '"*"': cannot lock ref '"*"': Unable to create '"*".lock': File exists.") ;;
                    ""|"Another git process seems to be running in this repository, e.g."|"Another git process seems to be running in this repository, or the lock file may be stale"|"an editor opened by 'git commit'. Please make sure all processes"|"are terminated then try again. If it still fails, a git process"|"may have crashed in this repository earlier:"|"remove the file manually to continue.") continue ;;
                    *) return 1 ;;
                esac ;;
            *) return 1 ;;
        esac
        _provenant_git_lock_rest=${_provenant_git_line#*"$_provenant_git_lock_marker"}
        _provenant_git_lock_path=${_provenant_git_lock_rest%%\'*}
        _provenant_git_lock_suffix=${_provenant_git_lock_rest#*\'}
        _provenant_git_lock_suffix=${_provenant_git_lock_suffix#*: }
        [ "$_provenant_git_lock_suffix" = "File exists." ] || return 1
        [ "$_provenant_git_lock_found" -eq 0 ] || return 1
        _provenant_git_lock_found=1
        case "$_provenant_git_lock_path" in *.lock) ;; *) return 1 ;; esac
        _provenant_git_dir=$("$_provenant_git_program" rev-parse --absolute-git-dir 2>/dev/null) || return 1
        _provenant_git_common=$("$_provenant_git_program" rev-parse --git-common-dir 2>/dev/null) || return 1
        case "$_provenant_git_lock_path" in
            /*) ;;
            *) _provenant_git_cwd=$(pwd -P) || return 1
               _provenant_git_lock_path=$_provenant_git_cwd/$_provenant_git_lock_path ;;
        esac
        case "$_provenant_git_dir" in
            /*) ;;
            *) _provenant_git_cwd=$(pwd -P) || return 1
               _provenant_git_dir=$_provenant_git_cwd/$_provenant_git_dir ;;
        esac
        case "$_provenant_git_common" in
            /*) ;;
            *) _provenant_git_cwd=$(pwd -P) || return 1
               _provenant_git_common=$_provenant_git_cwd/$_provenant_git_common ;;
        esac
        # A bound lane pins GIT_INDEX_FILE in the common dir while its git-dir
        # is the linked-worktree registration.
        case "$_provenant_git_command:$_provenant_git_lock_path" in
            add:"$_provenant_git_dir"/index.lock|commit:"$_provenant_git_dir"/index.lock) ;;
            add:"$_provenant_git_common"/index.lock|commit:"$_provenant_git_common"/index.lock) ;;
            update-ref:"$_provenant_git_dir"/refs/*.lock|update-ref:"$_provenant_git_common"/refs/*.lock) ;;
            *) return 1 ;;
        esac
    done < "$_provenant_git_tmp/stderr"
    [ "$_provenant_git_lock_found" -eq 1 ]
}

if [ -t 0 ] || [ -t 1 ] || [ -t 2 ]; then
    if [ -n "$GH_TOKEN" ]; then set -- -c credential.helper= -c "$_provenant_git_helper" "$@"; fi
    if [ -n "$_provenant_git_include" ]; then set -- -c "$_provenant_git_include" "$@"; fi
    exec "$_provenant_git_program" "$@"
fi
if ! command -v mktemp >/dev/null 2>&1 || ! command -v mkfifo >/dev/null 2>&1 || ! command -v tee >/dev/null 2>&1 || ! command -v tail >/dev/null 2>&1 || ! command -v rm >/dev/null 2>&1 || ! command -v sleep >/dev/null 2>&1; then
    if [ -n "$GH_TOKEN" ]; then set -- -c credential.helper= -c "$_provenant_git_helper" "$@"; fi
    if [ -n "$_provenant_git_include" ]; then set -- -c "$_provenant_git_include" "$@"; fi
    exec "$_provenant_git_program" "$@"
fi
if ! _provenant_git_retry_safe "$@"; then
    if [ -n "$GH_TOKEN" ]; then set -- -c credential.helper= -c "$_provenant_git_helper" "$@"; fi
    if [ -n "$_provenant_git_include" ]; then set -- -c "$_provenant_git_include" "$@"; fi
    exec "$_provenant_git_program" "$@"
fi
if [ -n "$GH_TOKEN" ]; then set -- -c credential.helper= -c "$_provenant_git_helper" "$@"; fi
if [ -n "$_provenant_git_include" ]; then set -- -c "$_provenant_git_include" "$@"; fi
_provenant_git_tmp=$(mktemp -d "${TMPDIR:-/tmp}/provenant-git.XXXXXX") || exec "$_provenant_git_program" "$@"
trap 'rm -rf "$_provenant_git_tmp"' 0
_provenant_git_child=
_provenant_git_signal() {
    _provenant_git_signal_name=$1
    _provenant_git_signal_status=$2
    if [ -n "$_provenant_git_child" ]; then
        kill -s "$_provenant_git_signal_name" "$_provenant_git_child" 2>/dev/null || :
        wait "$_provenant_git_child" 2>/dev/null || :
        _provenant_git_child=
    fi
    [ -z "$_provenant_git_stderr_tee_pid" ] || kill -s "$_provenant_git_signal_name" "$_provenant_git_stderr_tee_pid" 2>/dev/null || :
    [ -z "$_provenant_git_stdout_tee_pid" ] || kill -s "$_provenant_git_signal_name" "$_provenant_git_stdout_tee_pid" 2>/dev/null || :
    [ -z "$_provenant_git_stderr_tail_pid" ] || kill -s "$_provenant_git_signal_name" "$_provenant_git_stderr_tail_pid" 2>/dev/null || :
    [ -z "$_provenant_git_stdout_tail_pid" ] || kill -s "$_provenant_git_signal_name" "$_provenant_git_stdout_tail_pid" 2>/dev/null || :
    exit "$_provenant_git_signal_status"
}
trap '_provenant_git_signal HUP 129' HUP
trap '_provenant_git_signal INT 130' INT
trap '_provenant_git_signal TERM 143' TERM
_provenant_git_attempt=0
_provenant_git_backoff=50
while :; do
    _provenant_git_attempt=$((_provenant_git_attempt + 1))
    rm -f "$_provenant_git_tmp/stderr" "$_provenant_git_tmp/stdout" "$_provenant_git_tmp/err" "$_provenant_git_tmp/out" "$_provenant_git_tmp/err-capture" "$_provenant_git_tmp/out-capture"
    mkfifo "$_provenant_git_tmp/err" "$_provenant_git_tmp/out" "$_provenant_git_tmp/err-capture" "$_provenant_git_tmp/out-capture" || exec "$_provenant_git_program" "$@"
    # Give tail the FIFO pathname: reopening an inherited FIFO stdin can block
    # after tee exits (for example, uutils tail on Ubuntu 26.04).
    tail -c 8192 "$_provenant_git_tmp/err-capture" > "$_provenant_git_tmp/stderr" &
    _provenant_git_stderr_tail_pid=$!
    tail -c 1 "$_provenant_git_tmp/out-capture" > "$_provenant_git_tmp/stdout" &
    _provenant_git_stdout_tail_pid=$!
    tee "$_provenant_git_tmp/err-capture" < "$_provenant_git_tmp/err" >&2 &
    _provenant_git_stderr_tee_pid=$!
    tee "$_provenant_git_tmp/out-capture" < "$_provenant_git_tmp/out" &
    _provenant_git_stdout_tee_pid=$!
    "$_provenant_git_program" "$@" 2> "$_provenant_git_tmp/err" 1> "$_provenant_git_tmp/out" &
    _provenant_git_child=$!
    wait "$_provenant_git_child"
    _provenant_git_status=$?
    _provenant_git_child=
    wait "$_provenant_git_stderr_tee_pid"
    _provenant_git_stderr_status=$?
    wait "$_provenant_git_stdout_tee_pid"
    _provenant_git_stdout_status=$?
    wait "$_provenant_git_stderr_tail_pid"
    _provenant_git_stderr_tail_status=$?
    wait "$_provenant_git_stdout_tail_pid"
    _provenant_git_stdout_tail_status=$?
    _provenant_git_stderr_tee_pid=
    _provenant_git_stdout_tee_pid=
    _provenant_git_stderr_tail_pid=
    _provenant_git_stdout_tail_pid=
    rm -f "$_provenant_git_tmp/err" "$_provenant_git_tmp/out" "$_provenant_git_tmp/err-capture" "$_provenant_git_tmp/out-capture"
    if [ "$_provenant_git_status" -ne 128 ] || [ "$_provenant_git_stderr_status" -ne 0 ] || [ "$_provenant_git_stdout_status" -ne 0 ] || [ "$_provenant_git_stderr_tail_status" -ne 0 ] || [ "$_provenant_git_stdout_tail_status" -ne 0 ] || [ "$_provenant_git_attempt" -ge 5 ] || ! _provenant_git_retryable_lock || [ -s "$_provenant_git_tmp/stdout" ]; then
        exit "$_provenant_git_status"
    fi
    _provenant_git_jitter=$((($$ + _provenant_git_attempt * 37 + _provenant_git_attempt * _provenant_git_attempt * 11) % 50))
    _provenant_git_delay=$((_provenant_git_backoff + _provenant_git_jitter))
    sleep "0.$(printf '%03d' "$_provenant_git_delay")" || exit "$_provenant_git_status"
    _provenant_git_backoff=$((_provenant_git_backoff * 2))
done
"#,
    );
    Ok(bytes)
}

// Both adapter setup and the writer/publishing composition use the same
// executable selection, PATH and configuration policy.
fn install_git(
    bin: &Path,
    git: &Path,
    env: &mut Vec<(OsString, OsString)>,
    setup: &mut Vec<SetupStep>,
    options: &GitWrapper,
    wrapper: bool,
    policy: &Policy,
) -> Result<(), ProviderError> {
    let path = bin.join("git");
    let index = match env.iter().position(|(key, _)| key == "PATH") {
        Some(index) => index,
        None => {
            crate::launch::policy_warning(
                policy,
                "LANE_INSTALL_GIT_NONE",
                "the lane PATH is missing; system defaults will precede the private Git launcher",
            )?;
            env.push(("PATH".into(), "/usr/bin:/bin".into()));
            env.len() - 1
        }
    };
    let search_path = &env[index].1;
    let next_path = if std::env::split_paths(search_path).next().as_deref() == Some(bin) {
        search_path.clone()
    } else {
        match std::env::join_paths(
            std::iter::once(bin.to_owned()).chain(std::env::split_paths(search_path)),
        ) {
            Ok(value) => value,
            Err(_) if options.bound.is_none() && options.include.is_none() => {
                crate::launch::policy_warning(
                    policy,
                    "LANE_INSTALL_GIT_NONE_2",
                    "the unbound Git launcher cannot be encoded in PATH and was omitted",
                )?;
                return Ok(());
            }
            Err(_) => {
                let mut error = ProviderError::InvalidPath;
                if options.bound.is_some() {
                    error = policy.boundary_error(
                        "LANE_INSTALL_GIT_GIT_ISOLATION",
                        Facts::violation(
                            "the bound private Git launcher cannot be placed first in PATH",
                        ),
                        error,
                    );
                }
                if options.include.is_some() {
                    error = policy.boundary_error(
                        "LANE_LAUNCHSPEC_CONFIGURE_PUBLISHING_CREDENTIALS",
                        Facts::violation("the publishing credential configuration cannot be reached through the Git launcher"),
                        error,
                    );
                }
                return Err(error);
            }
        }
    };
    let step = if wrapper {
        SetupStep::WriteExecutable {
            path: path.clone(),
            bytes: git_wrapper(git, options)?,
        }
    } else {
        SetupStep::Symlink {
            link: path.clone(),
            target: git.to_owned(),
        }
    };
    setup.retain(|step| !matches!(step, SetupStep::WriteExecutable { path: existing, .. } | SetupStep::Symlink { link: existing, .. } if existing == &path));
    if !setup.contains(&SetupStep::CreateDir(bin.to_owned())) {
        setup.push(SetupStep::CreateDir(bin.to_owned()));
    }
    setup.push(step);
    env[index].1 = next_path;
    Ok(())
}

/// The lane's `gh` wrapper. `counter` is the quoted path of the invocation
/// count file: one byte appended per call (`O_APPEND`, no lock), so its size
/// is the count the host records at settlement. Only shell builtins run
/// before the real `gh`, so a sandbox that admits `/bin/sh` admits the
/// wrapper.
fn gh_wrapper(gh: &str, gh_config: Option<&str>, counter: &str, shim: &GhShim<'_>) -> String {
    let policy = shim.policy;
    let mut guard = format!(
        "gh_count_file={counter}\nif printf . >> \"$gh_count_file\" 2>/dev/null; then\n  gh_count_dots=\n  IFS= read -r gh_count_dots < \"$gh_count_file\" || :\n  gh_count=${{#gh_count_dots}}\n"
    );
    if shim.budget > 0 {
        let warning = quote(&format!(
            "(lanes.gh_budget = {}, source: {}). The call proceeds; batch reads, avoid polling and prefer one gh api graphql query over many calls.",
            shim.budget, shim.budget_source
        ));
        guard.push_str(&format!(
            "  if [ \"$gh_count\" -gt 0 ] && [ $((gh_count % {budget})) -eq 0 ]; then\n    printf 'warning: provenant: this lane has run gh %s times %s\\n' \"$gh_count\" {warning} >&2\n  fi\n",
            budget = shim.budget
        ));
    }
    guard.push_str("fi\n");
    if shim.label_ci_warning {
        guard.push_str("case \"$1 $2\" in\n  'pr create'|'pr edit')\n    for gh_arg in \"$@\"; do\n      case $gh_arg in\n        --label|--label=*|--add-label|--add-label=*|--remove-label|--remove-label=*|-l|-l?*)\n          printf '%s\\n' 'warning: provenant: a pull request label change starts CI workflows in this repository; change labels only when you mean to run them' >&2\n          break ;;\n      esac\n    done ;;\nesac\n");
    }
    for verb in &policy.deny_verbs {
        let words: Vec<_> = verb.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let conditions = words
            .iter()
            .enumerate()
            .map(|(i, word)| format!("[ \"${{{}}}\" = {} ]", i + 1, quote(word)))
            .collect::<Vec<_>>()
            .join(" && ");
        guard.push_str(&format!("if [ \"$#\" -ge {} ] && {conditions}; then\n  printf '%s\\n' 'warning: github.deny_verbs (advisory)' >&2\nfi\n", words.len()));
    }
    if !policy.deny_labels.is_empty() {
        guard.push_str("check_labels() {\n  short=false\n  case \"$1 $2\" in\n    'pr create'|'issue create') flag=--label; short=true ;;\n    'pr edit'|'issue edit') flag=--add-label ;;\n    *) return ;;\n  esac\n  shift 2\n  while [ \"$#\" -gt 0 ]; do\n    case \"$1\" in\n      --) break ;;\n      \"$flag\") shift; [ \"$#\" -gt 0 ] || break; value=$1 ;;\n      \"$flag\"=*) value=${1#*=} ;;\n      -l) if $short; then shift; [ \"$#\" -gt 0 ] || break; value=$1; else shift; continue; fi ;;\n      -l=*) if $short; then value=${1#-l=}; else shift; continue; fi ;;\n      -l?*) if $short; then value=${1#-l}; else shift; continue; fi ;;\n      *) shift; continue ;;\n    esac\n    while :; do\n      item=${value%%,*}\n      item=${item#\"${item%%[![:space:]]*}\"}\n      item=${item%\"${item##*[![:space:]]}\"}\n");
        for label in &policy.deny_labels {
            // Quoting the literal keeps shell metacharacters in labels inert.
            let label = label.trim();
            if !label.is_empty() {
                guard.push_str(&format!("      if [ \"$item\" = {} ]; then printf '%s\\n' 'warning: github.deny_labels (advisory)' >&2; fi\n", quote(label)));
            }
        }
        guard.push_str("      case \"$value\" in *,*) value=${value#*,} ;; *) break ;; esac\n    done\n    shift\n  done\n}\ncheck_labels \"$@\"\n");
    }
    guard.push_str(&pr_policy_guard(shim.pr_policy, shim.pr_source));
    let config = gh_config
        .map(|config| format!("GH_CONFIG_DIR={config}\nexport GH_CONFIG_DIR\n"))
        .unwrap_or_default();
    format!("#!/bin/sh\n{guard}{config}exec {} \"$@\"\n", quote(gh))
}

/// Canonical runtime paths supplied by the composition edge.
pub struct LaneRuntime<'a> {
    pub executable: &'a Path,
    /// Canonical host-selected Git, also pinned in the launcher and hook environments.
    pub git: &'a Path,
    pub state: &'a Path,
    /// Project checkout used to resolve project-specific admission settings.
    pub project: &'a Path,
    pub home: &'a Path,
    pub depth: u64,
    pub attempt: AttemptId,
    pub assets: &'a Path,
}

impl LaneRuntime<'_> {
    /// Short, attempt-specific path, including for deeply nested child stores.
    pub fn fabric_socket(attempt: AttemptId) -> PathBuf {
        let root = if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        };
        Path::new(root)
            .join(format!("provenant-fabric-{attempt}"))
            .join("relay.sock")
    }

    /// The environment every lane launcher pins: host identity, state roots
    /// and the selected Git. Paths must be absolute and UTF-8.
    pub(crate) fn pinned_environment(&self) -> Result<Vec<(&'static str, String)>, ProviderError> {
        let path = |path: &Path| {
            if !path.is_absolute() {
                return Err(ProviderError::InvalidPath);
            }
            path.to_str()
                .map(str::to_owned)
                .ok_or(ProviderError::InvalidPath)
        };
        path(self.executable)?;
        let build_admission = provenant_config::ResolvedAdmissionClass::resolve(
            "build",
            self.state,
            Some(self.project),
        );
        let build_admission_json =
            serde_json::to_string(&build_admission).map_err(|_| ProviderError::InvalidPath)?;
        Ok(vec![
            (consumer_env::AGENT_LABEL, format!("lane-{}", self.attempt)),
            (consumer_env::LANE_DEPTH, self.depth.to_string()),
            (consumer_env::PARENT_ATTEMPT_ID, self.attempt.to_string()),
            (RUN_STATE_DIRECTORY_ENV, path(self.state)?),
            (STATE_DIRECTORY_ENV, path(self.state)?),
            (consumer_env::ADMISSION_SLOT_STATE, path(self.state)?),
            ("PROVENANT_ADMISSION_CONFIG", build_admission_json),
            (consumer_env::HOME, path(self.home)?),
            (consumer_env::ROOT, path(self.assets)?),
            (consumer_env::GIT, path(self.git)?),
        ])
    }

    /// `scrubbed_git_config` is for a provider whose shell subprocesses lose
    /// `GIT_CONFIG_GLOBAL`: `scratch/bin/git` then wraps the selected Git and
    /// sets the variable itself, and restores its configured global file.
    pub(crate) fn git_environment(
        &self,
        scratch: &Path,
        env: &mut Vec<(OsString, OsString)>,
        setup: &mut Vec<SetupStep>,
        scrubbed_git_config: bool,
        policy: &Policy,
    ) -> Result<(), ProviderError> {
        // A private name also pins ordinary shell `git`, independently of
        // PATH's system shim and of the override executable's basename.
        install_git(
            &scratch.join("bin"),
            self.git,
            env,
            setup,
            &GitWrapper {
                scrub: scrubbed_git_config,
                hooks_path_reader: Some(self.executable.to_owned()),
                ..Default::default()
            },
            scrubbed_git_config,
            policy,
        )
    }

    /// The lane's own `provenant`: `scratch/bin/provenant` leads PATH and
    /// pins the lane's store, attempt and depth, with the same variables in
    /// the provider environment. An adapter that leaves Git to the shared
    /// finaliser installs only this.
    pub(crate) fn launcher(
        &self,
        scratch: &Path,
        env: &mut Vec<(OsString, OsString)>,
        setup: &mut Vec<SetupStep>,
        policy: &Policy,
    ) -> Result<(), ProviderError> {
        let authority = |detail: &'static str, error: ProviderError| {
            policy.boundary_error(
                "LANE_LANERUNTIME_ENVIRONMENT_AUTHORITY",
                Facts::violation(detail),
                error,
            )
        };
        // Pin the CLI's context in its launcher too: providers may replace
        // HOME or scrub the shell environment. Children still use the host's
        // configuration; writer Git identity is installed into a lane-private config
        // after adapter preparation, with custody in the private Run store.
        let pinned = self.pinned_environment().map_err(|error| {
            authority(
                "the required Provenant command environment cannot represent its selected paths",
                error,
            )
        })?;
        let admission_environment: Vec<_> = pinned
            .iter()
            .filter(|(key, _)| {
                matches!(
                    *key,
                    consumer_env::ADMISSION_SLOT_STATE | "PROVENANT_ADMISSION_CONFIG"
                )
            })
            .map(|(key, value)| ((*key).into(), value.as_str().into()))
            .collect();
        let mut script = String::from("#!/bin/sh\n");
        for (key, value) in pinned {
            if value.chars().any(char::is_control) {
                return Err(authority(
                    "the required Provenant command environment contains control characters",
                    ProviderError::InvalidPath,
                ));
            }
            script.push_str(&format!("export {key}={}\n", quote(&value)));
        }
        let executable = self.executable.to_str().ok_or_else(|| {
            authority(
                "the Provenant executable cannot be represented in the command environment",
                ProviderError::InvalidPath,
            )
        })?;
        if executable.chars().any(char::is_control) {
            return Err(authority(
                "the Provenant executable contains control characters in the command environment",
                ProviderError::InvalidPath,
            ));
        }
        script.push_str(&format!("exec {} \"$@\"\n", quote(executable)));
        let bin = scratch.join("bin");
        let search_path = env
            .iter()
            .rev()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| "/usr/bin:/bin".into());
        if std::env::split_paths(&search_path).next().as_deref() != Some(bin.as_path()) {
            match std::env::join_paths(
                std::iter::once(bin.clone()).chain(std::env::split_paths(&search_path)),
            ) {
                Ok(next) => {
                    env.retain(|(key, _)| key != "PATH");
                    env.push(("PATH".into(), next));
                }
                // The search path stays as it was; the pinned variables below
                // still name the lane for a `provenant` found elsewhere.
                Err(_) => crate::launch::policy_warning(
                    policy,
                    "LANE_LAUNCHER_PATH_NONE",
                    "the Provenant launcher directory cannot be encoded in PATH and was left off it",
                )?,
            }
        }
        if !setup.contains(&SetupStep::CreateDir(bin.clone())) {
            setup.push(SetupStep::CreateDir(bin.clone()));
        }
        setup.push(SetupStep::WriteExecutable {
            path: bin.join("provenant"),
            bytes: script.into_bytes(),
        });
        env.extend([
            (
                consumer_env::AGENT_LABEL.into(),
                format!("lane-{}", self.attempt).into(),
            ),
            (consumer_env::ROOT.into(), self.assets.into()),
            (consumer_env::GIT.into(), self.git.into()),
            (STATE_DIRECTORY_ENV.into(), self.state.into()),
            (
                consumer_env::LANE_DEPTH.into(),
                self.depth.to_string().into(),
            ),
            (
                consumer_env::PARENT_ATTEMPT_ID.into(),
                self.attempt.to_string().into(),
            ),
            (RUN_STATE_DIRECTORY_ENV.into(), self.state.into()),
        ]);
        env.retain(|(key, _)| {
            key != consumer_env::ADMISSION_SLOT_STATE && key != "PROVENANT_ADMISSION_CONFIG"
        });
        env.extend(admission_environment);
        Ok(())
    }

    /// Fabric reads WAL without writes; mutations use the attempt's host socket.
    pub(crate) fn grant(
        &self,
        profile: &mut ProviderProfileSpec,
        setup: &mut Vec<SetupStep>,
        hooks: bool,
    ) {
        let build_admission = provenant_config::ResolvedAdmissionClass::resolve(
            "build",
            self.state,
            Some(self.project),
        );
        let build_slots_ready = self.state.is_dir()
            && match provenant_os::admission::AdmissionSlots::provision(
                self.state,
                "build",
                build_admission.slots,
            ) {
                Ok(()) => true,
                Err(error) => {
                    provenant_records::warning::warn(
                        provenant_records::warning::Warning::new(
                            provenant_records::warning::ADMISSION_SLOTS_UNAVAILABLE,
                            format!("build admission slots unavailable to lanes: {error}"),
                            provenant_records::warning::detected_source(
                                provenant_records::warning::ADMISSION_SLOTS_UNAVAILABLE,
                            ),
                        )
                        .once_per_change(),
                    );
                    false
                }
            };
        profile
            .process_executables
            .extend([exact(self.executable), exact(self.git)]);
        profile.runtime_reads.extend([
            exact(self.executable),
            exact(self.git),
            exact(self.assets.join("release.json")),
        ]);
        // Homebrew Git links pcre2 and gettext from sibling kegs.
        let mut fabric_reads = vec![
            exact(self.state.join("config.toml")),
            exact(self.state.join("host-id")),
            // Host port overrides define lane worktree roots, which the
            // repository include check reads.
            exact(self.state.join("ports.json")),
            subtree(self.state.join("projects")),
        ];
        if build_slots_ready {
            fabric_reads.push(subtree(self.state.join("admission/build")));
        }
        for name in [
            "fabric/fabric.sqlite3",
            "fabric/fabric.sqlite3-wal",
            "fabric/fabric.sqlite3-shm",
            "fabric/fabric.sqlite3-journal",
        ] {
            fabric_reads.push(exact(self.state.join(name)));
        }
        profile.runtime_reads.extend(fabric_reads.iter().cloned());
        profile.fabric_state_reads.extend(fabric_reads);
        profile.fabric_socket = Some(exact(Self::fabric_socket(self.attempt)));
        if hooks {
            // Claude executes command hooks through its shell. This does not
            // enable the model's Bash tool.
            // macOS /bin/sh re-executes the selected system shell variant.
            profile
                .process_executables
                .extend(["/bin/sh", "/bin/bash", "/bin/zsh", "/bin/dash"].map(exact));
            let path = self.state.join("workflow");
            setup.push(SetupStep::CreateDir(path.clone()));
            profile.state_writes.push(subtree(path));
        }
    }
}

fn claude_shell(env: &[(OsString, OsString)]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut script = b"#!/bin/sh\n".to_vec();
    for name in [
        "PATH",
        "CARGO_BUILD_JOBS",
        "CARGO_INCREMENTAL",
        "CARGO_PROFILE_DEV_DEBUG",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_NOSYSTEM",
    ] {
        if let Some((_, value)) = env.iter().find(|(key, _)| key == name) {
            script.extend_from_slice(format!("export {name}='").as_bytes());
            for byte in value.as_os_str().as_bytes() {
                if *byte == b'\'' {
                    script.extend_from_slice(b"'\\''");
                } else {
                    script.push(*byte);
                }
            }
            script.extend_from_slice(b"'\n");
        }
    }
    script.extend_from_slice(b"exec /bin/bash -c \"$1\"\n");
    script
}

/// Shell that applies the private binding only when Git acts on the lane
/// checkout itself, and otherwise leaves the Git selectors and arguments as
/// the caller gave them. Either way the wrapper's own scrub that follows
/// (global and system configuration, credential helpers, exec path) still
/// applies, so a command for another repository never inherits the host's
/// credentials or identity. Git acts on the checkout when its physical working
/// directory (moved by any leading `-C`) lies inside the worktree and the
/// nearest `.git` entry walking up from there is the worktree's own marker.
/// Checkout discovery uses the native registration and clears inherited lane
/// selectors. Repository-creating and transport commands name their own targets,
/// so they never bind. The leading global options are Git's own list (`git help git`);
/// an option the parser does not know, or a missing value, means it cannot
/// tell where the subcommand starts, so it does not bind.
fn bound_exports(bound: &BoundGit) -> Result<String, ProviderError> {
    let worktree = quote_os(bound.worktree.as_os_str()).map_err(|_| ProviderError::InvalidPath)?;
    let mut exports = String::new();
    let mut names = Vec::new();
    for (key, value) in &bound.env {
        let key = key.to_str().ok_or(ProviderError::InvalidPath)?;
        names.push(key);
        exports.push_str(&format!(
            "  export {key}={}\n",
            quote_os(value).map_err(|_| ProviderError::InvalidPath)?
        ));
    }
    // Clear selectors not supplied by the lane before binding the checkout.
    let others: Vec<&str> = UNBOUND
        .into_iter()
        .filter(|name| !names.contains(name))
        .collect();
    let others = others.join(" ");
    Ok(format!(
        concat!(
            "lane_worktree={}\n",
            "lane_git_checkout_discovery() {{\n",
            "  case \"$1\" in\n",
            "    worktree) [ \"${{2:-}}\" = list ] ;;\n",
            "    rev-parse)\n",
            "      shift\n",
            "      [ \"$#\" -gt 0 ] || return 1\n",
            "      for lane_arg do\n",
            "        case \"$lane_arg\" in\n",
            "          --git-dir|--absolute-git-dir|--git-common-dir|--show-toplevel|--path-format=absolute|--path-format=relative) ;;\n",
            "          *) return 1 ;;\n",
            "        esac\n",
            "      done ;;\n",
            "    *) return 1 ;;\n",
            "  esac\n",
            "}}\n",
            "lane_git_bound() {{\n",
            "  lane_d=$(pwd -P) || return 1\n",
            "  while [ \"$#\" -gt 0 ]; do\n",
            "    case \"$1\" in\n",
            "      -C) [ \"$#\" -ge 2 ] || break; lane_d=$(cd \"$lane_d\" 2>/dev/null && cd \"$2\" 2>/dev/null && pwd -P) || return 1; shift 2 ;;\n",
            "      --git-dir|--work-tree|--git-dir=*|--work-tree=*) return 1 ;;\n",
            "      -c|--namespace|--config-env|--attr-source|--super-prefix) [ \"$#\" -ge 2 ] || return 1; shift 2 ;;\n",
            "      --namespace=*|--config-env=*|--attr-source=*|--super-prefix=*|--exec-path|--exec-path=*|--list-cmds=*) shift ;;\n",
            "      -v|--version|-h|--help|--html-path|--man-path|--info-path|-p|--paginate|-P|--no-pager) shift ;;\n",
            "      --no-replace-objects|--no-lazy-fetch|--no-optional-locks|--no-advice|--bare) shift ;;\n",
            "      --literal-pathspecs|--glob-pathspecs|--noglob-pathspecs|--icase-pathspecs) shift ;;\n",
            "      -*) return 1 ;;\n",
            "      *) break ;;\n",
            "    esac\n",
            "  done\n",
            "  case \"$1\" in init|clone|receive-pack|upload-pack|upload-archive) return 1 ;; esac\n",
            "  case \"$lane_d\" in \"$lane_worktree\"|\"$lane_worktree\"/*) ;; *) return 1 ;; esac\n",
            "  while [ \"$lane_d\" != \"$lane_worktree\" ]; do\n",
            "    if [ -e \"$lane_d/.git\" ] || [ -L \"$lane_d/.git\" ]; then return 1; fi\n",
            "    lane_d=${{lane_d%/*}}\n",
            "  done\n",
            "  if lane_git_checkout_discovery \"$@\"; then\n",
            "    unset {}\n",
            "    return 1\n",
            "  fi\n",
            "}}\n",
            "if lane_git_bound \"$@\"; then\n",
            "  unset {}\n",
            "{}",
            "fi\n",
        ),
        worktree,
        UNBOUND.join(" "),
        others,
        exports,
    ))
}

/// Selectors and identity a bound Git command must not inherit.
const UNBOUND: [&str; 9] = [
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_INDEX_FILE",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];

#[cfg(test)]
#[path = "lane/tests.rs"]
mod tests;
