//! Read-only edge resolution. No provider, database, or legacy-content reads.
use provenant_core::{RootInputs, Roots};
use provenant_os::git::{RepositoryPath, repository_path};
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
#[derive(Debug, Error)]
pub enum RootError {
    #[error("cannot resolve executable or root")]
    Io(#[from] io::Error),
    #[error("uninstalled binary requires an absolute directory in PROVENANT_ROOT")]
    Uninstalled,
    #[error("HOME must be an absolute directory")]
    Home,
    #[error("project must be a Git checkout")]
    Checkout,
    #[error(
        "session save requires a Git checkout from the working directory or --project PATH; change to the project checkout or pass --project PATH"
    )]
    SessionProjectMissing,
    #[error("invalid state root: {0}")]
    State(#[from] provenant_core::RootError),
}
impl RootError {
    /// Stable machine-readable category for failures at the process boundary.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Checkout | Self::State(_) => "INVALID",
            Self::Io(_) | Self::Uninstalled | Self::Home => "ROOT",
            Self::SessionProjectMissing => "SESSION_PROJECT_MISSING",
        }
    }
}
pub fn product_root() -> Result<PathBuf, RootError> {
    let executable = fs::canonicalize(std::env::current_exe()?)?;
    let parent = executable.parent().ok_or(RootError::Uninstalled)?;
    if parent.file_name() == Some(OsStr::new("bin")) {
        let candidate = parent.parent().ok_or(RootError::Uninstalled)?;
        if candidate.join("release.json").is_file() {
            return Ok(candidate.into());
        }
    }
    let root = PathBuf::from(
        std::env::var_os(provenant_core::consumer_env::ROOT).ok_or(RootError::Uninstalled)?,
    );
    if !root.is_absolute() || !root.is_dir() {
        return Err(RootError::Uninstalled);
    }
    Ok(fs::canonicalize(root)?)
}
pub fn selected_project(selected: Option<&Path>, check: bool) -> Result<PathBuf, RootError> {
    let path = match selected {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir()?,
    };
    // A selected path that does not resolve is the caller's fault.
    let path = fs::canonicalize(path).map_err(|error| match selected {
        Some(_) => RootError::Checkout,
        None => error.into(),
    })?;
    if !path.is_dir() {
        return Err(RootError::Checkout);
    }
    if check || selected.is_some() {
        // Explicit projects and checks require a real checkout. Default root
        // reporting remains process-free.
        // The isolated Git environment ignores inherited redirects and config.
        let root = git_checkout(&path)?;
        return Ok(root);
    }
    Ok(path)
}
fn git_checkout(path: &Path) -> Result<PathBuf, RootError> {
    repository_path(path, RepositoryPath::Toplevel).map_err(discovery_error)
}

fn discovery_error(error: io::Error) -> RootError {
    match error
        .into_inner()
        .and_then(|error| error.downcast::<provenant_os::git::DiscoveryError>().ok())
    {
        Some(error) => match *error {
            provenant_os::git::DiscoveryError::Canonicalize(error) => RootError::Io(error),
            _ => RootError::Checkout,
        },
        None => RootError::Checkout,
    }
}

fn session_project(selected: Option<&Path>) -> Result<PathBuf, RootError> {
    let cwd = fs::canonicalize(std::env::current_dir()?)?;
    if !cwd.is_dir() {
        return Err(RootError::SessionProjectMissing);
    }
    let Some(selected) = selected else {
        return git_checkout(&cwd).map_err(|_| RootError::SessionProjectMissing);
    };
    let selected = fs::canonicalize(selected).map_err(|_| RootError::SessionProjectMissing)?;
    if !selected.is_dir() {
        return Err(RootError::SessionProjectMissing);
    }
    Ok(git_checkout(&selected).unwrap_or(selected))
}

/// Warn when an explicit `--project` names a project other than the working
/// directory's. Saving the chair's own checkpoint crosses no real boundary, so
/// it proceeds under the selected project and names both paths here. A failed
/// observation is advisory: the save still resolves and reports real failures.
pub fn session_project_warning(selected: Option<&Path>) -> Option<String> {
    let selected = selected?;
    let cwd = fs::canonicalize(std::env::current_dir().ok()?).ok()?;
    let selected = fs::canonicalize(selected).ok()?;
    let cwd_checkout = git_checkout(&cwd).ok();
    cwd_checkout.as_ref()?;
    let selected_checkout = git_checkout(&selected).ok();
    let cwd_identity = project_identity(&cwd, cwd_checkout.as_deref()).ok()?;
    let selected_identity = project_identity(&selected, selected_checkout.as_deref()).ok()?;
    (cwd_identity != selected_identity).then(|| {
        format!(
            "working directory resolves to {}, but --project resolves to {}; saving the checkpoint under the selected project",
            cwd.display(),
            selected.display()
        )
    })
}

/// Git worktrees share one project identity. A non-Git directory is its own
/// project, matching the identity used by the session hook.
fn project_identity(path: &Path, checkout: Option<&Path>) -> Result<PathBuf, RootError> {
    match checkout {
        Some(checkout) => {
            repository_path(checkout, RepositoryPath::CommonDir).map_err(discovery_error)
        }
        None => Ok(path.to_owned()),
    }
}
/// Validate caller-selected roots before composing any leaf. This creates no
/// state and does not require a product installation for an unavailable owner.
pub fn validate_globals(
    globals: &provenant_cli::Globals,
    session_save: bool,
) -> Result<(), RootError> {
    if globals.state_dir.is_some() {
        resolve(
            globals,
            if session_save {
                Workspace::Directory
            } else {
                Workspace::Project
            },
            Product::Optional,
        )?;
    } else if globals.project.is_some() {
        if session_save {
            resolve(globals, Workspace::Directory, Product::Optional)?;
        } else {
            selected_project(globals.project.as_deref(), false)?;
        }
    }
    Ok(())
}

/// Where a command's workspace comes from.
#[derive(Clone, Copy)]
pub enum Workspace<'a> {
    /// The selected or working directory, without a Git probe.
    Directory,
    /// As `Directory`, except that a selected project must be a checkout.
    Project,
    /// The Git checkout holding the selected or working directory.
    Checkout,
    /// Session saves require a checkout and warn on conflicting selections.
    SessionSave,
    /// The home directory, for host-wide commands.
    Home,
    /// A canonical directory the command has already chosen.
    At(&'a Path),
    /// A path selected by the shared Git-layout resolver. The optional
    /// metadata directory is added as a hard boundary, including when a bare
    /// common directory is itself the workspace root.
    VerifiedLayout {
        root: &'a Path,
        git_metadata: Option<&'a Path>,
    },
}

/// Whether a command needs the installed product root. An optional product
/// root falls back to the workspace, which it then protects instead.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Product {
    Required,
    Optional,
}

/// One command's roots. Production reads `HOME`, the state root and harness
/// config roots from the environment only in [`resolve`].
#[derive(Debug, Clone)]
pub struct Resolved {
    pub assets: PathBuf,
    pub home: PathBuf,
    pub project: PathBuf,
    pub roots: Roots,
    /// `CLAUDE_CONFIG_DIR`, as the environment names it.
    pub claude_config: Option<PathBuf>,
    /// `CODEX_HOME`, as the environment names it.
    pub codex_home: Option<PathBuf>,
}

/// The one root resolver: the product root, the workspace, the canonical
/// home, the state root and the harness config roots, in that order.
pub fn resolve(
    globals: &provenant_cli::Globals,
    workspace: Workspace<'_>,
    product: Product,
) -> Result<Resolved, RootError> {
    let installed = match product {
        Product::Required => Some(product_root()?),
        Product::Optional => None,
    };
    let (project, home, git_metadata) = match workspace {
        Workspace::Home => {
            let home = home()?;
            (home.clone(), home, None)
        }
        Workspace::Directory => {
            let project = match &globals.project {
                Some(project) => fs::canonicalize(project).map_err(|_| RootError::Checkout)?,
                None => fs::canonicalize(std::env::current_dir()?)?,
            };
            (project, home()?, None)
        }
        Workspace::Project => (
            selected_project(globals.project.as_deref(), false)?,
            home()?,
            None,
        ),
        Workspace::Checkout => (
            selected_project(globals.project.as_deref(), true)?,
            home()?,
            None,
        ),
        Workspace::SessionSave => (session_project(globals.project.as_deref())?, home()?, None),
        Workspace::At(path) => (path.to_owned(), home()?, None),
        Workspace::VerifiedLayout { root, git_metadata } => (
            fs::canonicalize(root)?,
            home()?,
            git_metadata.map(fs::canonicalize).transpose()?,
        ),
    };
    let assets = match installed {
        Some(assets) => assets,
        None => product_root().unwrap_or_else(|_| project.clone()),
    };
    let mut inputs = RootInputs::new(home.clone(), assets.clone());
    // State admission consumes declarations, never an initial project's launch
    // classification. Launch preparation binds its own actual lane roots.
    for declaration in provenant_confinement::permissions::host_credential_declarations(|name| {
        std::env::var_os(name)
    }) {
        inputs.credential_roots.add_entry(declaration.root);
    }
    inputs.state_dir = globals.state_dir.clone();
    inputs.environment_state_dir =
        std::env::var_os(provenant_core::STATE_DIRECTORY_ENV).map(PathBuf::from);
    inputs.workspaces.push(project.clone());
    if let Some(metadata) = git_metadata
        && !inputs.git_metadata.contains(&metadata)
    {
        inputs.git_metadata.push(metadata);
    }
    let roots = provenant_os::fs::bind_roots(&inputs)?;
    report_warnings(&roots);
    Ok(Resolved {
        assets,
        home,
        project,
        roots,
        claude_config: std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        codex_home: std::env::var_os("CODEX_HOME").map(PathBuf::from),
    })
}

/// Resolve the verified layout owner for a selected checkout. Git commands
/// still run from that selected checkout; only primary-project configuration
/// and managed-path allocation use the returned layout.
pub fn project_layout(
    roots: &Roots,
    selected: &Path,
) -> Result<provenant_confinement::worktrees::ProjectLayout, Box<dyn std::error::Error>> {
    let git = provenant_os::git::git_executable().ok_or("Git executable unavailable")?;
    let utility = provenant_confinement::UtilityRuntime::read_only(&git, roots.state.as_path())?;
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let cancel = provenant_core::CancelToken::new();
    let budget = provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?;
    let discovered = utility.project_location(&executor, selected, budget, &cancel)?;
    let binding = provenant_config::bind_project(roots, discovered.location)?;
    // The utility owns bound layout resolution, including trusted local bare
    // provenance for a checkout-less common directory.
    Ok(utility.project_layout_for_binding(&executor, &binding, budget, &cancel)?)
}

/// Resolve a project layout without allocating a binding or updating its
/// saved primary hint. A bound project keeps its binding-verified layout,
/// including a bare common owner; unbound checkouts use Git's verified
/// inventory only.
pub fn project_layout_read_only(
    roots: &Roots,
    selected: &Path,
) -> Result<provenant_confinement::worktrees::ProjectLayout, Box<dyn std::error::Error>> {
    let git = provenant_os::git::git_executable().ok_or("Git executable unavailable")?;
    let utility = provenant_confinement::UtilityRuntime::read_only(&git, roots.state.as_path())?;
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let cancel = provenant_core::CancelToken::new();
    let budget = provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?;
    let discovered = utility.project_location(&executor, selected, budget, &cancel)?;
    if let Some(binding) = provenant_config::lookup_project(roots, &discovered.location)? {
        return Ok(utility.project_layout_for_binding(&executor, &binding, budget, &cancel)?);
    }
    let repo = utility.open_read_repo(&executor, selected, budget, &cancel)?;
    Ok(
        provenant_confinement::worktrees::project_layout_for_checkout(
            &executor, &repo, &utility, budget, &cancel,
        )?,
    )
}

/// Resolve a new state candidate with every captured root input intact.
pub fn state_candidate(context: &Roots, candidate: PathBuf) -> Result<Roots, RootError> {
    let roots = context.with_state_dir(candidate, &provenant_os::fs::SystemPathResolver)?;
    report_warnings(&roots);
    Ok(roots)
}

// Root findings are typed warnings now. The sink installed by the binary edge
// collapses repeats per invocation and remembers per-change keys in the state
// root, so no marker file is needed. State root is published first so a
// per-change key can be checked as soon as the warning arrives.
fn report_warnings(roots: &Roots) {
    crate::output::set_state_root(roots.state.as_path());
    for warning in roots.state.warnings() {
        provenant_records::warning::warn(
            provenant_records::Warning::new(
                provenant_records::warning::STATE_ROOT_OVERLAP,
                warning.message(),
                provenant_records::warning::detected_source(
                    provenant_records::warning::STATE_ROOT_OVERLAP,
                ),
            )
            .subject(warning.path.display().to_string())
            .next_step(provenant_records::command_result::NextStep::condition(
                "choose a state root outside the advisory location or pass --state-dir PATH",
            ))
            .once_per_change(),
        );
    }
}

/// Bind a child store's `state_dir` with its resolved parent's `home` and
/// `assets`. No environment is read.
pub fn child(home: &Path, assets: &Path, state_dir: PathBuf) -> Result<Roots, RootError> {
    let mut inputs = RootInputs::new(home.to_owned(), assets.to_owned());
    inputs.state_dir = Some(state_dir);
    let roots = provenant_os::fs::bind_roots(&inputs)?;
    report_warnings(&roots);
    Ok(roots)
}
/// Canonical home used by root selection and home-relative Fabric identity.
pub(crate) fn home() -> Result<PathBuf, RootError> {
    let home =
        PathBuf::from(std::env::var_os(provenant_core::consumer_env::HOME).ok_or(RootError::Home)?);
    if !home.is_absolute() {
        return Err(RootError::Home);
    }
    let home = fs::canonicalize(home).map_err(|_| RootError::Home)?;
    if !home.is_dir() {
        return Err(RootError::Home);
    }
    Ok(home)
}

#[cfg(test)]
mod tests {
    #[test]
    fn project_layout_restores_a_verified_primary_with_an_external_git_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let state = root.join("state");
        let checkout = root.join("checkout");
        let git_dir = root.join("git-metadata");
        let linked = root.join("linked");
        for path in [&home, &state, &checkout] {
            fs::create_dir_all(path)?;
        }
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;

        let mut inputs = RootInputs::new(home, checkout.clone());
        inputs.state_dir = Some(state);
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        provenant_os::fixture::run_git(
            &checkout,
            &[
                "init",
                "-q",
                "--separate-git-dir",
                git_dir.to_str().ok_or("non-UTF-8 fixture path")?,
            ],
        )?;
        fs::write(checkout.join("tracked.txt"), "base\n")?;
        provenant_os::fixture::run_git(&checkout, &["add", "tracked.txt"])?;
        provenant_os::fixture::run_git(&checkout, &["commit", "-qm", "base"])?;

        let primary = project_layout_read_only(&roots, &checkout)?;
        assert_eq!(primary.project(), Some(checkout.as_path()));
        assert_eq!(primary.root(), checkout);
        assert!(provenant_config::registered_projects(&roots)?.is_empty());

        let primary = project_layout(&roots, &checkout)?;
        assert_eq!(primary.project(), Some(checkout.as_path()));
        provenant_os::fixture::run_git(
            &checkout,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("non-UTF-8 fixture path")?,
            ],
        )?;

        let from_linked = project_layout(&roots, &linked)?;
        assert_eq!(from_linked.project(), Some(checkout.as_path()));
        assert_eq!(from_linked.root(), checkout);
        Ok(())
    }

    #[test]
    // Spec: docs/specs/run-git.md#project-layout-ownership
    fn read_only_layout_keeps_a_bound_bare_common_owner() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let state = root.join("state");
        let source = root.join("source");
        let common = root.join("bare-common");
        let linked = root.join("bare-linked");
        for path in [&home, &state, &source] {
            fs::create_dir_all(path)?;
        }
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        let mut inputs = RootInputs::new(home, source.clone());
        inputs.state_dir = Some(state);
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        provenant_os::fixture::run_git(&source, &["init", "-q", "--initial-branch=main"])?;
        fs::write(source.join("tracked.txt"), "base\n")?;
        provenant_os::fixture::run_git(&source, &["add", "tracked.txt"])?;
        provenant_os::fixture::run_git(&source, &["commit", "-qm", "base"])?;
        let common_text = common.to_str().ok_or("non-UTF-8 fixture path")?;
        provenant_os::fixture::run_git(
            &root,
            &[
                "clone",
                "-q",
                "--bare",
                source.to_str().ok_or("non-UTF-8 fixture path")?,
                common_text,
            ],
        )?;
        provenant_os::fixture::run_git(
            &root,
            &[
                "--git-dir",
                common_text,
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("non-UTF-8 fixture path")?,
                "HEAD",
            ],
        )?;
        provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(&common)?)?;

        // A bound bare common directory is the allocation owner with no
        // project checkout, whichever checkout or directory selects it.
        for selected in [&linked, &common] {
            let layout = project_layout_read_only(&roots, selected)?;
            assert_eq!(layout.root(), common.as_path());
            assert_eq!(layout.project(), None);
        }
        Ok(())
    }

    #[test]
    fn git_boundaries_use_existing_metadata_and_preserve_installed_release_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::*;
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let home = base.join("home");
        let state = base.join("state");
        let assets = state.join("releases/current");
        let project = base.join("project");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&assets)?;
        std::fs::create_dir_all(&project)?;
        let mut inputs = RootInputs::new(home, assets);
        inputs.state_dir = Some(state.clone());
        inputs.workspaces.push(project.clone());
        let roots = provenant_os::fs::bind_roots(&inputs)?;
        assert_eq!(roots.state.as_path(), state);
        // Installed release assets under the state root are expected
        // containment, not an advisory overlap.
        assert!(
            !roots
                .state
                .warnings()
                .iter()
                .any(|warning| warning.protected == inputs.checkout)
        );

        assert!(state_candidate(&roots, project.clone()).is_ok());
        // A workspace directory is not a protected boundary merely because a
        // prior layout used the name: only actual Git metadata is.
        let workspace_dir = project.join("shared");
        std::fs::create_dir(&workspace_dir)?;
        let roots = provenant_os::fs::bind_roots(&inputs)?;
        assert!(state_candidate(&roots, workspace_dir).is_ok());

        // A worktree marker can point outside the checkout, and its common
        // directory can be separate again. Every actual Git boundary holds.
        let common = base.join("metadata");
        let private = common.join("worktrees/lane");
        std::fs::create_dir_all(&private)?;
        std::fs::write(project.join(".git"), "gitdir: ../metadata/worktrees/lane\n")?;
        std::fs::write(private.join("commondir"), "../..\n")?;
        let roots = provenant_os::fs::bind_roots(&inputs)?;
        for metadata in [project.join(".git"), private, common] {
            assert!(matches!(
                state_candidate(&roots, metadata),
                Err(RootError::State(provenant_core::RootError::Protected {
                    boundary: provenant_core::RootBoundary::GitIsolation,
                    ..
                }))
            ));
        }
        Ok(())
    }

    #[test]
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    fn unusual_root_warning_is_a_typed_per_change_warning() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let checkout = root.join("checkout");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&checkout)?;
        let mut inputs = provenant_core::RootInputs::new(home, checkout.clone());
        inputs.state_dir = Some(checkout.join(".claude").join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let ((), warnings) = provenant_records::warning::capture(|| super::report_warnings(&roots));
        assert!(
            warnings.iter().any(|warning| {
                warning.code.as_ref() == provenant_records::warning::STATE_ROOT_OVERLAP.0
                    && warning.dedup == provenant_records::Dedup::PerChange
            }),
            "{warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn discovery_canonicalize_error_remains_io() {
        let cause = provenant_os::git::DiscoveryError::Canonicalize(std::io::Error::from(
            std::io::ErrorKind::NotFound,
        ));
        let error = super::discovery_error(std::io::Error::other(cause));
        assert!(
            matches!(error, super::RootError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
        );
    }

    #[test]
    fn root_errors_have_stable_codes() {
        use crate::roots::RootError;

        assert_eq!(RootError::Uninstalled.code(), "ROOT");
        assert_eq!(RootError::Home.code(), "ROOT");
        assert_eq!(RootError::Checkout.code(), "INVALID");
        assert_eq!(
            RootError::SessionProjectMissing.code(),
            "SESSION_PROJECT_MISSING"
        );
    }

    #[test]
    fn resolve_directory_workspace_uses_the_current_directory() {
        let globals = provenant_cli::Globals::default();
        let resolved = crate::roots::resolve(
            &globals,
            crate::roots::Workspace::Directory,
            crate::roots::Product::Optional,
        )
        .unwrap();
        assert_eq!(
            resolved.project,
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
        );
    }

    #[test]
    fn resolve_at_workspace_uses_the_supplied_directory() {
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path()).unwrap();
        let globals = provenant_cli::Globals::default();
        let resolved = crate::roots::resolve(
            &globals,
            crate::roots::Workspace::At(&path),
            crate::roots::Product::Optional,
        )
        .unwrap();
        assert_eq!(resolved.project, path);
    }

    #[test]
    fn child_resolves_the_supplied_state_directory() {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let home = base.join("home");
        let assets = base.join("assets");
        let state = base.join("state").join("child");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&assets).unwrap();
        let roots = crate::roots::child(&home, &assets, state.clone()).unwrap();
        assert_eq!(roots.state.as_path(), state);
    }
}
