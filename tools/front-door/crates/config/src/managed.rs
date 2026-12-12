//! Managed files use OS capabilities exclusively. Plans retain bounded
//! snapshots; every publication rechecks identity and bytes under owner locks.
use crate::inspection::InspectionEvidence;
use crate::release::{FILE_LIMIT, Release};
use provenant_core::{CancelToken, Clock, RelativePath, Roots, WaitBudget, default_state_home};
use provenant_os::fs::{
    Directory, FileKind, FsError, LockMode, Metadata, Publication, PublishMode,
};
use provenant_records::{
    AbsolutePath, CanonicalV1, FileDigest, Harness, HookAction, HookProtocol, InstallReceipt,
    Limits, OwnedEntry, OwnedValue, PathWire, ResolvedHarnessTarget, VersionInfo,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};
use thiserror::Error;

pub(crate) use provenant_records::INSTRUCTION_ASSET;

/// The name of the binary a release installs into the host's bin directory.
pub const STABLE_BINARY_NAME: &str = "provenant";

const PEER_AGENT_PLIST: &str = "Library/LaunchAgents/dev.provenant.peer.plist";
const TICK_AGENT_PLIST: &str = "Library/LaunchAgents/dev.provenant.tick.plist";

/// Shared path components for installed releases and their owned instructions.
/// `release_root` and name-based instruction recognition use the same shape.
const RELEASE_LAYOUT: ReleaseLayout = ReleaseLayout {
    container: "provenant",
    releases: "releases",
    instructions: "instructions",
};
#[derive(Clone, Copy)]
struct ReleaseLayout {
    container: &'static str,
    releases: &'static str,
    instructions: &'static str,
}

/// Why a hooks request cannot be honoured; shown with the `INSTALL_HOOKS_UNAVAILABLE` policy source.
pub const HOOKS_UNAVAILABLE_DETAIL: &str =
    "hooks requested but no selected harness has a hook specification; installing without hooks";

#[derive(Debug, Error)]
pub enum InstallError {
    #[error(transparent)]
    Fs(#[from] FsError),
    #[error(transparent)]
    Decode(#[from] provenant_records::DecodeError),
    #[error(transparent)]
    Encode(#[from] provenant_records::EncodeError),
    #[error(transparent)]
    PathWire(#[from] provenant_records::PathWireError),
    #[error("invalid absolute installation path: {0}")]
    Path(PathBuf),
    #[error("invalid release manifest: {0}")]
    Manifest(&'static str),
    #[error("release platform does not match selected target")]
    Platform,
    #[error(
        "release conflict: existing manifest {existing_manifest_digest}, requested manifest {requested_manifest_digest}; {recovery}"
    )]
    ReleaseConflict {
        existing_manifest_digest: FileDigest,
        requested_manifest_digest: FileDigest,
        recovery: &'static str,
    },
    #[error("release file bytes or mode differ: {0}")]
    Tampered(PathBuf),
    #[error("unmanaged destination conflicts: {0}")]
    Conflict(PathBuf),
    #[error(
        "peer-agent plist conflicts: {0}; move it aside, run launchctl bootout gui/$UID/dev.provenant.peer, then rerun install"
    )]
    PeerAgentConflict(PathBuf),
    #[error("destination changed since preview: {0}")]
    Drift(PathBuf),
    #[error("install lock is held by another process: {detail}")]
    LockHeld { detail: String },
    #[error("select at least one harness explicitly, without duplicates")]
    HarnessSelection,
    #[error(
        "hooks requested but no selected harness has a hook specification; set policy.INSTALL_HOOKS_UNAVAILABLE=warn to install without hooks"
    )]
    HooksUnavailable,
    #[error("invalid installation receipt: {0}; reinstall Provenant")]
    ReceiptDecode(#[source] provenant_records::DecodeError),
    #[error(transparent)]
    Config(#[from] crate::ConfigError),
    #[error("invalid harness configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("invalid harness configuration: {0}")]
    SharedSettingsNeverSynced(&'static str),
    #[error(
        "symlinked or non-regular harness config refused: {0}; replace the link with a regular copy, then rerun install"
    )]
    ConfigFile(PathBuf),
    #[error("preview output failed")]
    Preview(#[source] std::io::Error),
    #[error("release smoke check failed: {0}")]
    Smoke(#[source] std::io::Error),
    #[error("installation partially applied; resolve the failure and re-apply install")]
    Partial {
        completed: Vec<Action>,
        remaining: Vec<Action>,
        #[source]
        source: Box<InstallError>,
    },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    File { bytes: Vec<u8>, mode: u64 },
    Link(PathBuf),
    Other,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub(crate) value: Value,
    pub(crate) metadata: Metadata,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Create,
    Replace,
    Remove,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Action {
    pub path: AbsolutePath,
    pub disposition: Disposition,
    pub selector: String,
    pub before: Option<OwnedValue>,
    pub after: Option<OwnedValue>,
    pub identity: Option<EntryIdentity>,
    pub edits: Vec<SelectorChange>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelectorChange {
    pub selector: String,
    pub before: Option<serde_json::Value>,
    pub after: Option<serde_json::Value>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EntryIdentity {
    pub device: u64,
    pub inode: u64,
}
fn identity(snapshot: &Option<Snapshot>) -> Option<EntryIdentity> {
    snapshot.as_ref().map(|s| EntryIdentity {
        device: s.metadata.device,
        inode: s.metadata.inode,
    })
}
#[derive(Debug, Clone)]
pub struct HarnessTarget {
    pub harness: Harness,
    pub skills_dir: PathBuf,
    pub config_file: PathBuf,
    pub hook_file: Option<PathBuf>,
    pub instruction_file: Option<PathBuf>,
}
/// A registered account's configuration directory. The process edge reads the
/// registrations; install, sync and `check install` keep every one identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountHome {
    pub harness: Harness,
    pub label: String,
    pub home: PathBuf,
}
impl AccountHome {
    pub fn target(&self, user_home: &Path) -> HarnessTarget {
        HarnessTarget::at(self.harness, user_home, &self.home)
    }
}
/// Fixture-backed registration supplied by the CLI composition root.
/// `None` harness denotes Git, outside the managed harness configuration.
#[derive(Debug, Clone, Copy)]
pub struct HookRegistration {
    pub harness: Harness,
    pub action: HookAction,
    pub protocol: HookProtocol,
    pub event: &'static str,
    pub matcher: Option<&'static str>,
    pub timeout_seconds: Option<u64>,
}
#[derive(Debug, Clone)]
pub struct Targets {
    /// Effective host policy for this installation operation.
    pub policy: std::sync::Arc<provenant_records::policy::Policy>,
    pub roots: Roots,
    pub home: PathBuf,
    pub bin_dir: PathBuf,
    pub shared_instruction: PathBuf,
    pub harnesses: Vec<HarnessTarget>,
    pub adopt_existing: bool,
    pub hooks: bool,
    pub remove_hooks: bool,
    /// Rendered per-user LaunchAgent, supplied only by the process edge.
    pub peer_agent: Option<Vec<u8>>,
    /// Rendered host tick scheduler, supplied only by the process edge: the
    /// LaunchAgent plist on macOS, the systemd timer unit on Linux.
    pub tick_agent: Option<Vec<u8>>,
    /// The systemd service unit the Linux timer activates; `None` on macOS.
    pub tick_service: Option<Vec<u8>>,
    pub hook_specs: Vec<HookRegistration>,
    /// Installed timeout for chair hooks, from `hooks.timeout_secs`.
    pub hook_timeout_secs: u64,
    /// Registered account directories, which `check install` expects to be
    /// recorded targets. Supplied only by the process edge.
    pub accounts: Vec<AccountHome>,
    /// Allow-listed Claude settings kept identical across accounts.
    pub shared_settings: Option<crate::shared_settings::SharedSettings>,
    /// Overwrite locally edited shared settings instead of reporting them.
    pub force_settings: bool,
    pub protected_roots: Vec<PathBuf>,
    pub(crate) configured_homes: BTreeSet<Harness>,
    pub(crate) configured_configs: BTreeSet<Harness>,
    /// Harnesses whose home came from `CLAUDE_CONFIG_DIR`/`CODEX_HOME`.
    /// Uninstall limits these to the matching recorded target.
    pub(crate) environment_homes: BTreeSet<Harness>,
}
/// One receipt may record several targets of a harness, such as one per
/// `CLAUDE_CONFIG_DIR`. A target is its harness plus skills directory; every
/// harness entry belongs to the recorded target whose paths permit it.
pub(crate) type TargetId = (Harness, PathBuf);
impl HarnessTarget {
    pub(crate) fn id(&self) -> TargetId {
        (self.harness, self.skills_dir.clone())
    }
    /// The target of `harness` whose configuration directory is `base`.
    /// `home` is the user's home, which decides where Claude keeps its config file.
    pub fn at(harness: Harness, home: &Path, base: &Path) -> Self {
        let instruction = harness.spec().install.and_then(|install| {
            install
                .native
                .instructions
                .value
                .then_some(install.instruction_file)
                .flatten()
        });
        Self {
            harness,
            config_file: crate::harness::default_config(harness, home, base),
            hook_file: crate::harness::default_hooks(harness, base),
            skills_dir: base.join("skills"),
            instruction_file: instruction.map(|name| base.join(name)),
        }
    }
}
pub(crate) fn recorded_id(target: &ResolvedHarnessTarget) -> Result<TargetId, InstallError> {
    Ok((target.harness, target.skills_dir.to_path_buf()?))
}
impl Targets {
    /// Defaults from captured HOME. Composition applies explicit config/flag
    /// paths once before snapshotting; no environment is read in this crate.
    pub fn new(
        roots: Roots,
        home: &Path,
        harnesses: &[Harness],
        policy: std::sync::Arc<provenant_records::policy::Policy>,
    ) -> Self {
        let targets: Vec<_> = harnesses
            .iter()
            .filter(|h| h.spec().install.is_some())
            .map(|h| {
                let base = h.spec().install.map_or("", |install| install.home);
                HarnessTarget::at(*h, home, &home.join(base))
            })
            .collect();
        let hook_harnesses = targets
            .iter()
            .map(|target| target.harness)
            .collect::<Vec<_>>();
        let hook_specs = crate::hooks::registrations(&hook_harnesses);
        Self {
            policy,
            roots,
            home: home.to_path_buf(),
            bin_dir: home.join(".local/bin"),
            shared_instruction: home.join(".agents/AGENTS.md"),
            harnesses: targets,
            adopt_existing: false,
            hooks: false,
            remove_hooks: false,
            peer_agent: None,
            tick_agent: None,
            tick_service: None,
            hook_specs,
            hook_timeout_secs: crate::DEFAULT_HOOK_TIMEOUT_SECS,
            accounts: Vec::new(),
            shared_settings: None,
            force_settings: false,
            protected_roots: Vec::new(),
            configured_homes: BTreeSet::new(),
            configured_configs: BTreeSet::new(),
            environment_homes: BTreeSet::new(),
        }
    }
    /// Composition calls this after config, environment and flags. Resolve
    /// parents only: final config symlinks and whole skills links stay visible.
    pub fn resolve_destinations(
        &mut self,
        resolver: &impl provenant_core::PathResolver,
    ) -> Result<(), InstallError> {
        let resolve = |path: &Path| -> Result<PathBuf, InstallError> {
            resolver.resolve_existing_ancestor(path).map_err(|source| {
                InstallError::Fs(FsError::Io {
                    operation: "resolve install destination",
                    path: path.into(),
                    source,
                })
            })
        };
        let destination = |path: &Path| -> Result<PathBuf, InstallError> {
            let parent = path
                .parent()
                .ok_or_else(|| InstallError::Conflict(path.into()))?;
            let name = path
                .file_name()
                .ok_or_else(|| InstallError::Conflict(path.into()))?;
            Ok(resolve(parent)?.join(name))
        };
        self.bin_dir = resolve(&self.bin_dir)?;
        for target in &mut self.harnesses {
            target.skills_dir = destination(&target.skills_dir)?;
            target.config_file = destination(&target.config_file)?;
            target.hook_file = target.hook_file.as_deref().map(destination).transpose()?;
            target.instruction_file = target
                .instruction_file
                .as_deref()
                .map(destination)
                .transpose()?;
        }
        let global = destination(&self.shared_instruction)?;
        if self
            .protected_roots
            .iter()
            .any(|root| global.starts_with(root))
        {
            return Err(InstallError::Conflict(global));
        }
        self.shared_instruction = global;
        self.validate()
    }

    /// Validate all destinations before any source or harness file is read.
    pub fn validate(&self) -> Result<(), InstallError> {
        if self.harnesses.is_empty()
            || self
                .harnesses
                .iter()
                .map(|h| h.harness)
                .collect::<BTreeSet<_>>()
                .len()
                != self.harnesses.len()
        {
            return Err(InstallError::HarnessSelection);
        }
        // Hooks apply to the selected harnesses that have specs. When none does
        // the install proceeds without hooks (the installer reports the skip once);
        // only an owner who set INSTALL_HOOKS_UNAVAILABLE=refuse gets a stop.
        if self.hooks
            && !self.harnesses.iter().any(|target| {
                self.hook_specs
                    .iter()
                    .any(|spec| spec.harness == target.harness)
            })
            && self
                .policy
                .check(
                    "INSTALL_HOOKS_UNAVAILABLE",
                    provenant_records::policy::Facts::violation(HOOKS_UNAVAILABLE_DETAIL),
                )
                .blocks()
        {
            return Err(InstallError::HooksUnavailable);
        }
        normal_absolute(&self.home)?;
        for root in &self.protected_roots {
            normal_absolute(root)?;
            if self.roots.state.as_path().starts_with(root) {
                return Err(InstallError::Conflict(self.roots.state.as_path().into()));
            }
        }
        normal_absolute(&self.bin_dir)?;
        let mut file_paths = BTreeSet::new();
        let mut skills_paths = BTreeSet::new();
        for h in &self.harnesses {
            if !skills_paths.insert(h.skills_dir.clone()) {
                return Err(InstallError::Conflict(h.skills_dir.clone()));
            }
            for path in std::iter::once(&h.config_file)
                .chain(h.hook_file.iter())
                .chain(h.instruction_file.iter())
            {
                if !file_paths.insert(path.clone()) {
                    return Err(InstallError::Conflict(path.clone()));
                }
            }
            normal_absolute(&h.skills_dir)?;
            normal_absolute(&h.config_file)?;
            if let Some(path) = &h.hook_file {
                normal_absolute(path)?;
            }
            if let Some(p) = &h.instruction_file {
                normal_absolute(p)?;
            }
        }
        for path in file_paths.iter().chain(skills_paths.iter()).chain([
            &self.bin_dir.join(crate::STABLE_BINARY_NAME),
            &self.shared_instruction,
        ]) {
            if path.starts_with(self.roots.state.as_path())
                || self
                    .protected_roots
                    .iter()
                    .any(|root| path.starts_with(root))
            {
                return Err(InstallError::Conflict(path.clone()));
            }
        }
        for path in &file_paths {
            if skills_paths
                .iter()
                .any(|directory| path.starts_with(directory))
                || file_paths
                    .iter()
                    .any(|other| path != other && path.starts_with(other))
            {
                return Err(InstallError::Conflict(path.clone()));
            }
        }
        Ok(())
    }
    /// The check replacement for [`Targets::new`]: its roots come from the
    /// recorded install receipt, never from the caller's HOME. `None` means
    /// nothing is installed at this state root.
    pub fn for_receipt(
        roots: Roots,
        policy: std::sync::Arc<provenant_records::policy::Policy>,
    ) -> Result<Option<Self>, InstallError> {
        let path = roots.state.as_path().join("install/receipt.json");
        let Some(snapshot) = snapshot_scoped(&path, roots.state.as_path())? else {
            return Ok(None);
        };
        let Value::File { bytes, mode: 0o600 } = &snapshot.value else {
            return Err(InstallError::Conflict(path));
        };
        let receipt = decode_recorded_receipt(bytes, roots.state.as_path())?;
        Self::from_receipt(roots, &receipt, policy).map(Some)
    }
    fn from_receipt(
        roots: Roots,
        receipt: &InstallReceipt,
        policy: std::sync::Arc<provenant_records::policy::Policy>,
    ) -> Result<Self, InstallError> {
        let home = recorded_home(receipt, roots.state.as_path())?;
        let shared_instruction = receipt
            .entries
            .iter()
            .find(|entry| entry.selector == "shared-instruction")
            .map(|entry| entry.path.to_path_buf())
            .transpose()?
            .unwrap_or_else(|| home.join(".agents/AGENTS.md"));
        let harnesses = receipt
            .harness_targets
            .iter()
            .map(|target| {
                Ok(HarnessTarget {
                    harness: target.harness,
                    skills_dir: target.skills_dir.to_path_buf()?,
                    config_file: target.config_file.to_path_buf()?,
                    hook_file: target
                        .hook_file
                        .as_ref()
                        .map(AbsolutePath::to_path_buf)
                        .transpose()?,
                    instruction_file: target
                        .instruction_file
                        .as_ref()
                        .map(AbsolutePath::to_path_buf)
                        .transpose()?,
                })
            })
            .collect::<Result<Vec<_>, InstallError>>()?;
        Ok(Self {
            policy,
            roots,
            bin_dir: receipt.bin_dir.to_path_buf()?,
            home,
            shared_instruction,
            harnesses,
            adopt_existing: false,
            hooks: false,
            remove_hooks: false,
            peer_agent: None,
            tick_agent: None,
            tick_service: None,
            hook_specs: crate::hooks::registrations(&receipt.harnesses),
            hook_timeout_secs: crate::DEFAULT_HOOK_TIMEOUT_SECS,
            accounts: Vec::new(),
            shared_settings: None,
            force_settings: false,
            protected_roots: Vec::new(),
            configured_homes: BTreeSet::new(),
            configured_configs: BTreeSet::new(),
            environment_homes: BTreeSet::new(),
        })
    }
}
/// The home whose recorded roots the receipt names, recovered from the receipt
/// and its state root. The caller's HOME is never consulted.
fn recorded_home(receipt: &InstallReceipt, state_root: &Path) -> Result<PathBuf, InstallError> {
    let bin_dir = receipt.bin_dir.to_path_buf()?;
    let mut paths = vec![bin_dir.clone()];
    let mut candidates = Vec::new();
    if let Some(home) = default_state_home(state_root) {
        candidates.push(home.to_path_buf());
    }
    if let Some(shared) = receipt
        .entries
        .iter()
        .find(|entry| entry.selector == "shared-instruction")
    {
        let shared = shared.path.to_path_buf()?;
        paths.push(shared.clone());
        if let Some(home) = shared.parent().and_then(Path::parent) {
            candidates.push(home.to_path_buf());
        }
    }
    for target in &receipt.harness_targets {
        let recorded = [
            Some(&target.skills_dir),
            Some(&target.config_file),
            target.hook_file.as_ref(),
            target.instruction_file.as_ref(),
        ];
        for path in recorded.into_iter().flatten() {
            paths.push(path.to_path_buf()?);
        }
        // A harness directory proposes a home only at its default location:
        // an overridden one (`CODEX_HOME` and the like) can live anywhere, and
        // its ancestor is not the user's home.
        if let Some(install) = target.harness.spec().install {
            let skills = target.skills_dir.to_path_buf()?;
            let base = Path::new(install.home).components().count();
            if let Some(home) = skills.ancestors().nth(base + 1)
                && skills.parent() == Some(home.join(install.home).as_path())
            {
                candidates.push(home.to_path_buf());
            }
        }
    }
    if bin_dir.ends_with(Path::new(".local/bin"))
        && let Some(home) = bin_dir.ancestors().nth(2)
    {
        candidates.push(home.to_path_buf());
    }
    let covers = |candidate: &Path| {
        paths
            .iter()
            .filter(|path| path.starts_with(candidate))
            .count()
    };
    let home = candidates
        .into_iter()
        .filter(|candidate| {
            candidate.is_absolute()
                && candidate.parent().is_some()
                && candidate.as_path() != Path::new("/")
        })
        .max_by_key(|candidate| (covers(candidate), candidate.components().count()))
        .unwrap_or(bin_dir);
    Ok(home)
}
#[derive(Debug, Clone)]
pub(crate) struct Desired {
    pub(crate) value: Value,
    harness: Option<Harness>,
    selector: String,
}
#[derive(Debug)]
pub struct Snapshots {
    entries: BTreeMap<PathBuf, Option<Snapshot>>,
    receipt: Option<InstallReceipt>,
    harness: crate::harness::HarnessPlan,
    stale_targets: BTreeSet<TargetId>,
}
#[derive(Debug)]
pub struct InstallPlan {
    targets: Targets,
    release: Release,
    before: Snapshots,
    desired: BTreeMap<PathBuf, Desired>,
    receipt: InstallReceipt,
    actions: Vec<Action>,
    manual_includes: Vec<ManualInclude>,
}
/// Re-previews allowed after a live harness rewrites its own JSON file.
const JSON_DRIFT_RETRIES: usize = 2;
impl InstallPlan {
    /// Whether `path` is a harness-owned JSON file that install merges keys
    /// into, such as `.claude.json`, which a running harness rewrites freely.
    fn merges_json_into(&self, path: &Path) -> bool {
        path.extension().is_some_and(|ext| ext == "json")
            && self.before.harness.owned.iter().any(|entry| {
                matches!(entry.expected, OwnedValue::Selector { .. })
                    && entry.path.to_path_buf().is_ok_and(|owned| owned == path)
            })
    }
    pub fn findings(&self) -> &[InstallFinding] {
        &self.before.harness.findings
    }
    pub fn actions(&self) -> &[Action] {
        &self.actions
    }
}
#[derive(Debug, Serialize)]
pub struct InstallOutcome {
    pub findings: Vec<InstallFinding>,
    pub actions: Vec<Action>,
    pub manual_includes: Vec<ManualInclude>,
    pub dry_run: bool,
    /// The target already matched the recorded receipt, so the install wrote
    /// nothing and the caller can skip straight to verification.
    #[serde(default)]
    pub already_installed: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManualInclude {
    pub path: AbsolutePath,
    pub include: AbsolutePath,
}

/// Preview must succeed before any root, lock, staging file or receipt is made.
pub trait InstallReporter {
    /// Called under the install lock after rechecking an exact match or absence,
    /// before unlinking or forgetting an already missing managed agent.
    fn before_remove(&mut self, _action: &Action) -> std::io::Result<()> {
        Ok(())
    }
    fn findings(&mut self, _findings: &[InstallFinding]) -> std::io::Result<()> {
        Ok(())
    }
    fn preview(&mut self, actions: &[Action]) -> std::io::Result<()>;
    fn manual_includes(&mut self, _includes: &[ManualInclude]) -> std::io::Result<()> {
        Ok(())
    }
}
/// Real process access belongs to binary composition/supervisor. Implementations
/// must run version/help with a 30-second budget and capped output, no probes.
pub trait ReleaseSmoke {
    fn check(&self, release: &Release, cancel: &CancelToken) -> std::io::Result<VersionInfo>;
}

impl Snapshots {
    pub fn capture(release: &Release, targets: &Targets) -> Result<Self, InstallError> {
        targets.validate()?;
        let desired = desired(release, targets)?;
        let snapshot = |path: &Path| snapshot_scoped(path, targets.roots.state.as_path());
        let installed = release_root(
            targets.roots.state.as_path(),
            release.manifest.source_digest,
        );
        let manifest_path = installed.join("release.json");
        let manifest_snapshot = snapshot(&manifest_path)?;
        let completed = match &manifest_snapshot {
            None => false,
            Some(Snapshot {
                value: Value::File { bytes, mode: 0o600 },
                ..
            }) if bytes == &release.manifest_bytes => true,
            Some(Snapshot {
                value: Value::File { bytes, mode: 0o600 },
                ..
            }) => {
                return Err(InstallError::ReleaseConflict {
                    existing_manifest_digest: CanonicalV1::file_digest(bytes),
                    requested_manifest_digest: CanonicalV1::file_digest(&release.manifest_bytes),
                    recovery: "select a new source digest or manually remove the immutable release after checking its links",
                });
            }
            Some(_) => return Err(InstallError::Tampered(manifest_path)),
        };
        validate_release_inventory(release, &installed, targets.roots.state.as_path(), false)?;

        let receipt_path = targets.roots.state.as_path().join("install/receipt.json");
        let receipt_snapshot = snapshot(&receipt_path)?;
        let receipt = match &receipt_snapshot {
            None => None,
            Some(Snapshot {
                value: Value::File { bytes, mode: 0o600 },
                ..
            }) => Some(decode_receipt(bytes, targets)?),
            Some(_) => return Err(InstallError::Conflict(receipt_path.clone())),
        };
        let findings = receipt
            .as_ref()
            .map(Decoded::findings)
            .transpose()?
            .unwrap_or_default();
        let stale_targets = receipt
            .as_ref()
            .map(|decoded| decoded.stale_targets.clone())
            .unwrap_or_default();
        let receipt = receipt.map(|decoded| decoded.receipt);
        let selected: BTreeSet<_> = targets.harnesses.iter().map(HarnessTarget::id).collect();
        let mut paths: BTreeSet<_> = desired.keys().cloned().collect();
        if let Some(previous) = &receipt {
            for entry in &previous.entries {
                if entry.selector == "binary"
                    || entry.selector == "shared-instruction"
                    || scheduler_entry(&entry.selector)
                    || entry_owner(entry, previous, targets.roots.state.as_path())?
                        .is_some_and(|owner| selected.contains(&owner))
                {
                    paths.insert(entry.path.to_path_buf()?);
                }
            }
        }

        let mut entries = BTreeMap::new();
        for path in paths {
            let current = if path == manifest_path {
                manifest_snapshot.clone()
            } else {
                snapshot_scoped(&path, targets.roots.state.as_path())?
            };
            if completed && path.starts_with(&installed) && current.is_none() {
                return Err(InstallError::Tampered(path));
            }
            entries.insert(path, current);
        }
        entries.insert(receipt_path, receipt_snapshot);
        let mut harness =
            crate::harness::capture(release, targets, &mut entries, receipt.as_ref())?;
        harness.findings.extend(findings);
        Ok(Self {
            entries,
            receipt,
            harness,
            stale_targets,
        })
    }
}

fn validate_release_inventory(
    release: &Release,
    installed: &Path,
    state_root: &Path,
    remove_staging: bool,
) -> Result<(), InstallError> {
    let inventory = directory_scoped(installed, state_root, false)
        .and_then(|dir| crate::release::inventory_held(installed, &dir, remove_staging));
    match inventory {
        Ok(paths) => {
            for path in paths {
                if !release.files.contains_key(&path) {
                    return Err(InstallError::Tampered(installed.join(path)));
                }
            }
            Ok(())
        }
        Err(InstallError::Fs(error)) if error.is_not_found() => Ok(()),
        Err(error) => Err(error),
    }
}

fn desired(
    release: &Release,
    targets: &Targets,
) -> Result<BTreeMap<PathBuf, Desired>, InstallError> {
    targets.validate()?;
    let root = release_root(
        targets.roots.state.as_path(),
        release.manifest.source_digest,
    );
    let mut result = BTreeMap::new();
    let mut insert =
        |p: PathBuf, value: Value, harness, selector: String| -> Result<(), InstallError> {
            normal_absolute(&p)?;
            if targets
                .protected_roots
                .iter()
                .any(|root| p.starts_with(root))
            {
                return Err(InstallError::Conflict(p));
            }
            if selector != "release"
                && (p.starts_with(targets.roots.state.as_path())
                    || p.starts_with(&release.source)
                    || release.source.starts_with(&p))
            {
                return Err(InstallError::Conflict(p));
            }
            if result
                .insert(
                    p.clone(),
                    Desired {
                        value,
                        harness,
                        selector,
                    },
                )
                .is_some()
            {
                return Err(InstallError::Conflict(p));
            }
            Ok(())
        };
    for (path, (bytes, mode)) in &release.files {
        insert(
            root.join(path),
            Value::File {
                bytes: bytes.clone(),
                mode: *mode,
            },
            None,
            "release".into(),
        )?;
    }
    insert(
        root.join("release.json"),
        Value::File {
            bytes: release.manifest_bytes.clone(),
            mode: 0o600,
        },
        None,
        "release".into(),
    )?;
    let binary_asset = Path::new("bin").join(crate::STABLE_BINARY_NAME);
    if !release.files.contains_key(&binary_asset) {
        return Err(InstallError::Manifest("missing executable"));
    }
    insert(
        targets.bin_dir.join(crate::STABLE_BINARY_NAME),
        Value::Link(root.join(&binary_asset)),
        None,
        "binary".into(),
    )?;
    if let Some(bytes) = &targets.peer_agent {
        let home =
            provenant_os::fs::canonicalize(&targets.home).unwrap_or_else(|_| targets.home.clone());
        let path = home.join(PEER_AGENT_PLIST);
        insert(
            path,
            Value::File {
                bytes: bytes.clone(),
                mode: 0o600,
            },
            None,
            "peer-agent".into(),
        )?;
    }
    if let Some(bytes) = &targets.tick_agent {
        let home =
            provenant_os::fs::canonicalize(&targets.home).unwrap_or_else(|_| targets.home.clone());
        let mut units = vec![("tick-agent", bytes, Some(home.join(TICK_AGENT_PLIST)))];
        if let Some(service) = &targets.tick_service {
            units = vec![
                (
                    "tick-agent",
                    bytes,
                    Some(systemd_user_dir(&home).join(LINUX_TIMER)),
                ),
                (
                    "tick-service",
                    service,
                    Some(systemd_user_dir(&home).join(LINUX_SERVICE)),
                ),
            ];
        }
        for (selector, bytes, path) in units {
            let path = path.ok_or(InstallError::InvalidConfig(
                "tick agent artifact name is not declared",
            ))?;
            insert(
                path,
                Value::File {
                    bytes: bytes.clone(),
                    mode: 0o600,
                },
                None,
                selector.into(),
            )?;
        }
    }
    for target in &targets.harnesses {
        let mut skills = BTreeMap::new();
        for path in release.files.keys() {
            let mut components = path.components();
            if let (
                Some(Component::Normal(area)),
                Some(Component::Normal(name)),
                Some(Component::Normal(file)),
                None,
            ) = (
                components.next(),
                components.next(),
                components.next(),
                components.next(),
            ) && (area == "skills" || area == "library")
                && file == "SKILL.md"
                && skills
                    .insert(name.to_os_string(), Path::new(area).join(name))
                    .is_some()
            {
                return Err(InstallError::Manifest("duplicate retained skill name"));
            }
        }
        for (name, relative) in skills {
            insert(
                target.skills_dir.join(&name),
                Value::Link(root.join(relative)),
                Some(target.harness),
                "skill".into(),
            )?;
        }
        if let Some(path) = &target.instruction_file
            && release.files.contains_key(Path::new(INSTRUCTION_ASSET))
        {
            insert(
                path.clone(),
                Value::Link(root.join(INSTRUCTION_ASSET)),
                Some(target.harness),
                "instruction".into(),
            )?;
        }
    }
    if release.files.contains_key(Path::new(INSTRUCTION_ASSET)) {
        insert(
            targets.shared_instruction.clone(),
            Value::Link(root.join(INSTRUCTION_ASSET)),
            None,
            "shared-instruction".into(),
        )?;
    }
    let paths: Vec<_> = result.keys().collect();
    for pair in paths.windows(2) {
        if let [a, b] = pair
            && b.starts_with(a)
        {
            return Err(InstallError::Conflict((*b).clone()));
        }
    }
    Ok(result)
}
/// Where state keeps the immutable files of the release with `digest`.
pub fn release_root(state: &Path, digest: provenant_records::SourceDigest) -> PathBuf {
    state.join(RELEASE_LAYOUT.releases).join(digest.to_string())
}

fn release_asset_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    for releases in path.ancestors().skip(1) {
        if !releases
            .file_name()
            .is_some_and(|name| name == RELEASE_LAYOUT.releases)
        {
            continue;
        }
        let Ok(relative) = path.strip_prefix(releases) else {
            continue;
        };
        let mut components = relative.components();
        let Some(Component::Normal(digest)) = components.next() else {
            continue;
        };
        if digest
            .to_str()
            .is_none_or(|text| provenant_records::SourceDigest::parse(text).is_err())
        {
            continue;
        }
        let mut asset = PathBuf::new();
        for component in components {
            if !matches!(component, Component::Normal(_)) {
                asset.clear();
                break;
            }
            asset.push(component.as_os_str());
        }
        if asset.as_os_str().is_empty() {
            continue;
        }
        let Some(root) = releases.parent() else {
            continue;
        };
        let Some(container) = root.parent() else {
            continue;
        };
        if !container
            .file_name()
            .is_some_and(|name| name == RELEASE_LAYOUT.container)
        {
            continue;
        }
        let Some(data) = container.parent() else {
            continue;
        };
        if !data.is_absolute()
            || !data
                .components()
                .any(|component| matches!(component, Component::Normal(_)))
        {
            continue;
        }
        return Some(asset);
    }
    None
}

fn release_link_matches(current: &Value, desired: &Value) -> bool {
    let (Value::Link(current), Value::Link(desired)) = (current, desired) else {
        return false;
    };
    release_asset_path(current)
        .zip(release_asset_path(desired))
        .is_some_and(|(current, desired)| current == desired)
}

fn declared_agent_path(path: &Path, selector: &str, home: &Path) -> bool {
    let plist = match selector {
        "peer-agent" => PEER_AGENT_PLIST,
        "tick-agent" => TICK_AGENT_PLIST,
        _ => return false,
    };
    home.join(plist) == path
}

fn declared_binary_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|actual| actual == STABLE_BINARY_NAME)
}

/// Return an asset path inside any declared Provenant release tree, regardless
/// of its data root name. This recognizes binary, skill and instruction links
/// across release roots without decoding a receipt.
pub fn release_instruction_asset(path: &Path) -> Option<PathBuf> {
    let asset = release_asset_path(path)?;
    asset
        .strip_prefix(RELEASE_LAYOUT.instructions)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())?;
    Some(asset)
}

/// The single per-user agent belongs only to an account's default state root.
pub fn peer_agent_plist(state: &Path) -> Option<PathBuf> {
    default_state_home(state).map(|home| home.join(PEER_AGENT_PLIST))
}

const LINUX_TIMER: &str = "provenant-tick.timer";
const LINUX_SERVICE: &str = "provenant-tick.service";

/// The systemd user unit directory: `$XDG_CONFIG_HOME/systemd/user` when that
/// is an absolute path, else `~/.config/systemd/user`.
pub fn systemd_user_dir(home: &Path) -> PathBuf {
    user_dir_in(home, std::env::var_os("XDG_CONFIG_HOME"))
}

/// [`systemd_user_dir`] with the `XDG_CONFIG_HOME` value supplied by the caller.
pub fn user_dir_in(home: &Path, config_home: Option<std::ffi::OsString>) -> PathBuf {
    match config_home.map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir.join("systemd/user"),
        _ => home.join(".config/systemd/user"),
    }
}

/// The host tick shares the per-user default-state ownership scope.
pub fn tick_agent_plist(state: &Path) -> Option<PathBuf> {
    default_state_home(state).map(|home| home.join(TICK_AGENT_PLIST))
}

/// The Linux systemd user timer, in the same ownership scope.
pub fn tick_timer_path(state: &Path) -> Option<PathBuf> {
    default_state_home(state).map(|home| systemd_user_dir(home).join(LINUX_TIMER))
}

/// The service the Linux timer activates.
pub fn tick_service_path(state: &Path) -> Option<PathBuf> {
    default_state_home(state).map(|home| systemd_user_dir(home).join(LINUX_SERVICE))
}

/// Receipt entries the scheduler owns, whichever platform wrote them.
fn scheduler_entry(selector: &str) -> bool {
    matches!(selector, "tick-agent" | "tick-service")
}

fn validate_removal(
    path: &Path,
    targets: &Targets,
    source: Option<&Path>,
) -> Result<(), InstallError> {
    normal_absolute(path)?;
    if path.starts_with(targets.roots.state.as_path())
        || source.is_some_and(|root| path.starts_with(root) || root.starts_with(path))
        || targets
            .protected_roots
            .iter()
            .any(|root| path.starts_with(root))
    {
        return Err(InstallError::Conflict(path.into()));
    }
    Ok(())
}

pub(crate) fn owned(value: &Value) -> Result<OwnedValue, InstallError> {
    match value {
        Value::File { bytes, mode } => Ok(OwnedValue::File {
            extra: Default::default(),
            digest: CanonicalV1::file_digest(bytes),
            mode: *mode,
        }),
        Value::Link(target) => Ok(OwnedValue::Link {
            extra: Default::default(),
            target: AbsolutePath::new(target)?,
        }),
        Value::Other => Err(InstallError::Manifest("unsupported ownership value")),
    }
}
pub(crate) fn matches_owned(value: &Value, expected: &OwnedValue) -> bool {
    owned(value).is_ok_and(|v| &v == expected)
}

pub fn plan_install(
    release: Release,
    targets: Targets,
    mut snapshots: Snapshots,
) -> Result<InstallPlan, InstallError> {
    let mut desired = desired(&release, &targets)?;
    for (path, value) in &snapshots.harness.files {
        normal_absolute(path)?;
        if desired.contains_key(path)
            || path.starts_with(targets.roots.state.as_path())
            || path.starts_with(&release.source)
            || release.source.starts_with(path)
            || targets
                .protected_roots
                .iter()
                .any(|root| path.starts_with(root))
        {
            return Err(InstallError::Conflict(path.clone()));
        }
        desired.insert(
            path.clone(),
            Desired {
                value: value.clone(),
                harness: None,
                selector: "config".into(),
            },
        );
    }
    let state_root = targets.roots.state.as_path();
    let selected: BTreeSet<_> = targets.harnesses.iter().map(HarnessTarget::id).collect();
    let mut actions = Vec::new();
    let mut entries = snapshots.harness.owned.clone();
    let mut manual_includes = Vec::new();
    for (path, want) in &desired {
        let previous = snapshots
            .entries
            .get(path)
            .ok_or_else(|| InstallError::Drift(path.clone()))?;
        if previous
            .as_ref()
            .is_none_or(|snapshot| snapshot.value != want.value)
        {
            let immutable = want.selector == "release";
            if let Some(current) = previous {
                let was_owned = snapshots.receipt.as_ref().is_some_and(|receipt| {
                    receipt.entries.iter().any(|entry| {
                        entry
                            .path
                            .to_path_buf()
                            .is_ok_and(|owned_path| &owned_path == path)
                            && matches_owned(&current.value, &entry.expected)
                    })
                });
                let home = provenant_os::fs::canonicalize(&targets.home)
                    .unwrap_or_else(|_| targets.home.clone());
                let adopt_binary = want.selector == "binary"
                    && declared_binary_name(path)
                    && (release_link_matches(&current.value, &want.value)
                        || (targets.adopt_existing && matches!(current.value, Value::File { .. })));
                let adopt_release_link = matches!(
                    want.selector.as_str(),
                    "skill" | "instruction" | "shared-instruction"
                ) && release_link_matches(&current.value, &want.value);
                let adopt_agent = declared_agent_path(path, &want.selector, &home)
                    && matches!(current.value, Value::File { .. });
                // The shared instructions file belongs to the release like the
                // harness ones. Adopt anything provenant already pointed here
                // or content that equals the release asset; everything else is
                // user content only an explicit adoption may replace.
                let adopt_shared = want.selector == "shared-instruction"
                    && match &current.value {
                        Value::Link(target) => {
                            targets.adopt_existing || shared_instructions_link(target)
                        }
                        Value::File { bytes, .. } => {
                            targets.adopt_existing
                                || release
                                    .files
                                    .get(Path::new(INSTRUCTION_ASSET))
                                    .is_some_and(|(wanted, _)| bytes == wanted)
                        }
                        _ => false,
                    };
                if want.selector == "instruction"
                    && !was_owned
                    && matches!(current.value, Value::File { .. })
                {
                    // A file that already names the shared instructions includes them itself.
                    let shared = targets.home.join(".agents/AGENTS.md");
                    let shared = shared.to_string_lossy();
                    let already_includes_shared = matches!(
                        &current.value,
                        Value::File { bytes, .. }
                            if [b"~/.agents/AGENTS.md".as_slice(), shared.as_bytes()]
                                .iter()
                                .any(|name| bytes.windows(name.len()).any(|part| part == *name))
                    );
                    if !already_includes_shared && let Value::Link(include) = &want.value {
                        manual_includes.push(ManualInclude {
                            path: AbsolutePath::new(path)?,
                            include: AbsolutePath::new(include)?,
                        });
                    }
                    continue;
                }
                let release_root = release_root(
                    targets.roots.state.as_path(),
                    release.manifest.source_digest,
                );
                let complete = snapshots
                    .entries
                    .get(&release_root.join("release.json"))
                    .is_some_and(Option::is_some);
                if immutable && complete {
                    return Err(InstallError::Tampered(path.clone()));
                }
                if !immutable
                    && !was_owned
                    && !adopt_binary
                    && !adopt_release_link
                    && !adopt_agent
                    && !adopt_shared
                    && want.selector != "config"
                {
                    if want.selector == "peer-agent" {
                        return Err(InstallError::PeerAgentConflict(path.clone()));
                    }
                    return Err(InstallError::Conflict(path.clone()));
                }
            }
            actions.push(Action {
                path: AbsolutePath::new(path)?,
                disposition: if previous.is_some() {
                    Disposition::Replace
                } else {
                    Disposition::Create
                },
                selector: want.selector.clone(),
                before: previous
                    .as_ref()
                    .and_then(|snapshot| owned(&snapshot.value).ok()),
                after: Some(owned(&want.value)?),
                identity: identity(previous),
                edits: Vec::new(),
            });
        }
        if want.selector != "release" && want.selector != "config" {
            entries.push(OwnedEntry {
                extra: Default::default(),
                path: AbsolutePath::new(path)?,
                harness: want.harness,
                selector: want.selector.clone(),
                expected: owned(&want.value)?,
            });
        }
    }

    // Selected targets and the stable binary drop old owned paths that are
    // no longer desired. Exact old links become Remove actions; edited links
    // are relinquished as unmanaged state. Missing links are already settled.
    // Entries of unselected targets, including other targets of a selected
    // harness, carry over unchanged.
    if let Some(previous) = &snapshots.receipt {
        for entry in &previous.entries {
            let owner = entry_owner(entry, previous, state_root)?;
            if owner
                .as_ref()
                .is_some_and(|id| snapshots.stale_targets.contains(id))
            {
                continue;
            }
            if matches!(entry.expected, OwnedValue::Selector { .. }) {
                if !owner.is_some_and(|id| selected.contains(&id)) {
                    entries.push(entry.clone());
                }
                continue;
            }
            if entries.iter().any(|current| current.path == entry.path)
                || manual_includes
                    .iter()
                    .any(|include| include.path == entry.path)
            {
                continue;
            }
            if entry.selector == "peer-agent" {
                entries.push(entry.clone());
                continue;
            }
            if !matches!(
                entry.selector.as_str(),
                "binary" | "tick-agent" | "tick-service" | "shared-instruction"
            ) {
                let Some(owner) = owner else {
                    continue;
                };
                if !selected.contains(&owner) {
                    entries.push(entry.clone());
                    continue;
                }
            }
            let path = entry.path.to_path_buf()?;
            let current = snapshots
                .entries
                .get(&path)
                .ok_or_else(|| InstallError::Drift(path.clone()))?;
            if current
                .as_ref()
                .is_some_and(|before| matches_owned(&before.value, &entry.expected))
                || current.is_none()
                    && matches!(
                        entry.selector.as_str(),
                        "tick-agent" | "tick-service" | "shared-instruction"
                    )
            {
                actions.push(Action {
                    path: entry.path.clone(),
                    disposition: Disposition::Remove,
                    selector: entry.selector.clone(),
                    before: current.as_ref().map(|_| entry.expected.clone()),
                    after: None,
                    identity: identity(current),
                    edits: Vec::new(),
                });
            } else if matches!(
                entry.selector.as_str(),
                "tick-agent" | "tick-service" | "shared-instruction"
            ) {
                snapshots.harness.findings.push(InstallFinding {
                    rule: "relinquished_modified_entry".into(),
                    detail: None,
                    path: entry.path.clone(),
                });
            }
        }
    }

    for action in &actions {
        if action.disposition == Disposition::Remove {
            let path = action.path.to_path_buf()?;
            validate_removal(&path, &targets, Some(&release.source))?;
        }
    }
    for action in &mut actions {
        if let Ok(path) = action.path.to_path_buf() {
            action.edits = snapshots
                .harness
                .changes
                .get(&path)
                .cloned()
                .unwrap_or_default();
        }
    }
    let mut resolved_targets = BTreeMap::new();
    if let Some(previous) = &snapshots.receipt {
        for target in &previous.harness_targets {
            let id = recorded_id(target)?;
            if !selected.contains(&id) && !snapshots.stale_targets.contains(&id) {
                resolved_targets.insert(id, target.clone());
            }
        }
    }
    for target in &targets.harnesses {
        resolved_targets.insert(
            target.id(),
            ResolvedHarnessTarget {
                extra: Default::default(),
                harness: target.harness,
                skills_dir: AbsolutePath::new(&target.skills_dir)?,
                config_file: AbsolutePath::new(&target.config_file)?,
                hook_file: target
                    .hook_file
                    .as_deref()
                    .map(AbsolutePath::new)
                    .transpose()?,
                instruction_file: target
                    .instruction_file
                    .as_deref()
                    .map(AbsolutePath::new)
                    .transpose()?,
                hooks_relinquished: snapshots.harness.relinquished.contains(&target.id()),
            },
        );
    }
    distinct_target_paths(resolved_targets.values())?;
    let harnesses: Vec<_> = resolved_targets
        .keys()
        .map(|(harness, _)| *harness)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let receipt = InstallReceipt {
        extra: Default::default(),
        schema_version: provenant_records::INSTALL_RECEIPT_SCHEMA_VERSION,
        state_format_version: provenant_records::STATE_FORMAT_VERSION,
        live_record_format: Some(provenant_records::LIVE_RECORD_FORMAT),
        source_digest: release.manifest.source_digest,
        manifest_digest: CanonicalV1::file_digest(&release.manifest_bytes),
        asset_digest: release.manifest.asset_digest,
        target: release.manifest.target.clone(),
        toolchain: release.manifest.toolchain.clone(),
        bin_dir: AbsolutePath::new(&targets.bin_dir)?,
        harnesses,
        harness_targets: resolved_targets.into_values().collect(),
        entries,
        // Install does not invent migration ids; the runner records them on the
        // receipt and a rebuild carries them forward.
        migrations: snapshots
            .receipt
            .as_ref()
            .map(|receipt| receipt.migrations.clone())
            .unwrap_or_default(),
    };
    let receipt_path = targets.roots.state.as_path().join("install/receipt.json");
    let bytes = provenant_records::encode(&receipt)?;
    if bytes.len() as u64 > Limits::CONFIG.max_bytes {
        return Err(InstallError::Manifest("receipt byte bound"));
    }
    let current = snapshots
        .entries
        .get(&receipt_path)
        .ok_or_else(|| InstallError::Drift(receipt_path.clone()))?;
    if current.as_ref().is_none_or(|snapshot| {
        snapshot.value
            != (Value::File {
                bytes: bytes.clone(),
                mode: 0o600,
            })
    }) {
        actions.push(receipt_action(&receipt_path, current, &bytes)?);
    }

    // Publish release contents first, then release.json as its completion
    // marker, then the stable command, selected harness links, and receipt.
    actions.sort_by_key(|action| {
        let path = action.path.to_path_buf().ok();
        match action.selector.as_str() {
            "release"
                if path
                    .as_deref()
                    .is_some_and(|p| p.file_name() == Some(OsStr::new("release.json"))) =>
            {
                1
            }
            "release" => 0,
            "binary" => 2,
            "receipt" => 5,
            _ => 4,
        }
    });
    Ok(InstallPlan {
        targets,
        release,
        before: snapshots,
        desired,
        receipt,
        actions,
        manual_includes,
    })
}

fn receipt_action(
    path: &Path,
    current: &Option<Snapshot>,
    bytes: &[u8],
) -> Result<Action, InstallError> {
    Ok(Action {
        path: AbsolutePath::new(path)?,
        disposition: if current.is_some() {
            Disposition::Replace
        } else {
            Disposition::Create
        },
        selector: "receipt".into(),
        before: current
            .as_ref()
            .and_then(|snapshot| owned(&snapshot.value).ok()),
        after: Some(OwnedValue::File {
            extra: Default::default(),
            digest: CanonicalV1::file_digest(bytes),
            mode: 0o600,
        }),
        identity: identity(current),
        edits: Vec::new(),
    })
}

pub struct InstallContext<'a> {
    pub clock: &'a dyn Clock,
    pub budget: WaitBudget,
    pub cancel: &'a CancelToken,
}

/// Advisory identity of the process that owns `install.lock`. Published while
/// the lock is held so a waiter whose bounded wait expired can name the holder.
#[derive(Debug, Serialize, Deserialize)]
struct InstallLockHolder {
    pid: u32,
    started_at_unix_seconds: u64,
    version: String,
}

impl InstallLockHolder {
    fn detail(&self) -> String {
        format!(
            "pid {}, started {}, version {}",
            self.pid, self.started_at_unix_seconds, self.version
        )
    }
}

fn install_lock_holder_path(install_root: &Path) -> PathBuf {
    install_root.join("lock-holder.json")
}

/// Publish under the lock. A failure is advisory: the install still proceeds.
fn publish_install_lock_holder(install_root: &Path, clock: &dyn Clock) -> impl Drop {
    let path = install_lock_holder_path(install_root);
    // Advisory holder identity: sample wall time at the injected clock boundary,
    // falling back to zero when the clock cannot be read.
    let started_at_unix_seconds = clock.try_unix_seconds().unwrap_or(0);
    let holder = InstallLockHolder {
        pid: std::process::id(),
        started_at_unix_seconds,
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    if let Ok(bytes) = serde_json::to_vec(&holder)
        && let Ok(mut file) = std::fs::File::create(&path)
    {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        let _ = file.write_all(&bytes);
    }
    InstallLockHolderGuard(path)
}

struct InstallLockHolderGuard(PathBuf);

impl Drop for InstallLockHolderGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn install_lock_holder_detail(install_root: &Path) -> String {
    std::fs::read(install_lock_holder_path(install_root))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<InstallLockHolder>(&bytes).ok())
        .map(|holder| holder.detail())
        .unwrap_or_else(|| "holder details unavailable".to_owned())
}

/// The recorded target and the requested one name the same version, artefact
/// and owned entries. The migration log is a history of steps, not a target,
/// so a later migration never turns an unchanged install into a rewrite.
fn same_install_target(current: &InstallReceipt, target: &InstallReceipt) -> bool {
    let mut current = current.clone();
    current.migrations.clear();
    let mut target = target.clone();
    target.migrations.clear();
    current == target
}

pub fn install(
    plan: &InstallPlan,
    context: &InstallContext<'_>,
    reporter: &mut dyn InstallReporter,
    smoke: &dyn ReleaseSmoke,
    dry_run: bool,
) -> Result<InstallOutcome, InstallError> {
    let receipt = plan.receipt.clone();
    let receipt_bytes = provenant_records::encode(&receipt)?;
    if receipt_bytes.len() as u64 > Limits::CONFIG.max_bytes {
        return Err(InstallError::Manifest("receipt byte bound"));
    }
    let actions = plan.actions.clone();
    reporter.preview(&actions).map_err(InstallError::Preview)?;
    reporter
        .manual_includes(&plan.manual_includes)
        .map_err(InstallError::Preview)?;
    reporter
        .findings(plan.findings())
        .map_err(InstallError::Preview)?;
    if dry_run {
        return Ok(InstallOutcome {
            findings: plan.findings().to_vec(),
            actions: actions.clone(),
            manual_includes: plan.manual_includes.clone(),
            dry_run: true,
            already_installed: false,
        });
    }
    crate::release::verify_binary_identity(&plan.release, smoke, context.cancel)?;

    let state_root = plan.targets.roots.state.as_path();
    let install_root = plan.targets.roots.state.as_path().join("install");
    let dir = directory_scoped(&install_root, state_root, true)?;
    let _lock = dir
        .lock(
            OsStr::new("install.lock"),
            LockMode::Exclusive,
            context.budget,
            context.cancel,
            context.clock,
        )
        .map_err(|error| match error {
            FsError::LockTimeout { .. } => InstallError::LockHeld {
                detail: install_lock_holder_detail(&install_root),
            },
            other => InstallError::Fs(other),
        })?;
    let _holder = publish_install_lock_holder(&install_root, context.clock);
    // Under the lock, an unchanged target is a no-op: report it so the caller
    // can skip straight to verification instead of rewriting owned files.
    if read_receipt(&plan.targets)?.is_some_and(|current| same_install_target(&current, &receipt)) {
        return Ok(InstallOutcome {
            findings: plan.findings().to_vec(),
            actions: Vec::new(),
            manual_includes: plan.manual_includes.clone(),
            dry_run: false,
            already_installed: true,
        });
    }
    // Validate the complete preview before the first authoritative file write.
    for (path, before) in &plan.before.entries {
        if &snapshot_scoped(path, plan.targets.roots.state.as_path())? != before {
            return Err(InstallError::Drift(path.clone()));
        }
    }
    let release_root = release_root(
        plan.targets.roots.state.as_path(),
        plan.release.manifest.source_digest,
    );
    let unfinished = plan
        .before
        .entries
        .get(&release_root.join("release.json"))
        .is_some_and(Option::is_none);
    // Only the lock holder may collect abandoned staging files. A concurrent
    // preview ignores those names so it cannot interrupt a live publication.
    validate_release_inventory(&plan.release, &release_root, state_root, unfinished)?;
    let mut completed = Vec::new();
    for (index, action) in actions.iter().enumerate() {
        let result = (|| {
            let path = action.path.to_path_buf()?;
            if context.cancel.is_cancelled() {
                return Err(InstallError::Fs(FsError::Cancelled { path }));
            }
            let before = plan
                .before
                .entries
                .get(&path)
                .ok_or_else(|| InstallError::Drift(path.clone()))?;
            recheck(&path, before, state_root)?;
            if action.disposition == Disposition::Remove {
                reporter
                    .before_remove(action)
                    .map_err(InstallError::Preview)?;
                recheck(&path, before, state_root)?;
                if before.is_some() {
                    remove_entry(&path, state_root)
                } else {
                    Ok(())
                }
            } else {
                let value = if action.selector == "receipt" {
                    Value::File {
                        bytes: receipt_bytes.clone(),
                        mode: 0o600,
                    }
                } else {
                    plan.desired
                        .get(&path)
                        .ok_or_else(|| InstallError::Drift(path.clone()))?
                        .value
                        .clone()
                };
                publish(&path, &value, before.is_some(), state_root)
            }
        })();
        if let Err(source) = result {
            return Err(InstallError::Partial {
                completed,
                remaining: actions.iter().skip(index).cloned().collect(),
                source: Box::new(source),
            });
        }
        completed.push(action.clone());
    }
    Ok(InstallOutcome {
        actions: completed,
        manual_includes: plan.manual_includes.clone(),
        findings: plan.findings().to_vec(),
        dry_run: false,
        already_installed: false,
    })
}
/// Preview and apply, repeating both up to twice when the only change since
/// preview is a harness-owned JSON file install merges keys into. A running
/// harness rewrites such files often; any other change still refuses.
pub fn plan_and_install(
    release: &Release,
    targets: &Targets,
    context: &InstallContext<'_>,
    reporter: &mut dyn InstallReporter,
    smoke: &dyn ReleaseSmoke,
    dry_run: bool,
) -> Result<InstallOutcome, InstallError> {
    let mut retries = 0;
    loop {
        let snapshots = Snapshots::capture(release, targets)?;
        let plan = plan_install(release.clone(), targets.clone(), snapshots)?;
        match install(&plan, context, reporter, smoke, dry_run) {
            Err(InstallError::Drift(path))
                if retries < JSON_DRIFT_RETRIES && plan.merges_json_into(&path) =>
            {
                retries += 1;
            }
            result => return result,
        }
    }
}
pub(crate) fn recheck(
    path: &Path,
    before: &Option<Snapshot>,
    root: &Path,
) -> Result<(), InstallError> {
    if &snapshot_scoped(path, root)? != before {
        return Err(InstallError::Drift(path.into()));
    }
    Ok(())
}
pub(crate) fn publish(
    path: &Path,
    value: &Value,
    replace: bool,
    root: &Path,
) -> Result<(), InstallError> {
    let parent = path
        .parent()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let name = path
        .file_name()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let dir = directory_scoped(parent, root, true)?;
    let mode = if replace {
        PublishMode::Replace
    } else {
        PublishMode::NoReplace
    };
    match value {
        Value::File {
            bytes,
            mode: permissions,
        } => {
            durable(filesystem_operation(
                &dir,
                name,
                Some(bytes),
                FilesystemOperation::Publish,
                || {
                    dir.atomic_write_with_permissions(
                        name,
                        ".provenant-staging.",
                        bytes,
                        *permissions as u32,
                        mode,
                    )
                },
            )?)?;
            Ok(())
        }
        Value::Link(target) => {
            let temporary = provenant_os::fs::temporary_name()?;
            dir.symlink(target, &temporary)?;
            let result = if replace {
                dir.replace(&temporary, &dir, name)
            } else {
                dir.rename_noreplace(&temporary, &dir, name)
            };
            if let Err(error) = result {
                let _ = dir.unlink(&temporary);
                return Err(error.into());
            }
            filesystem_operation(&dir, name, None, FilesystemOperation::SyncLink, || {
                dir.sync()
            })?;
            Ok(())
        }
        Value::Other => Err(InstallError::Conflict(path.into())),
    }
}
pub(crate) fn remove_entry(path: &Path, root: &Path) -> Result<(), InstallError> {
    let parent = path
        .parent()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let name = path
        .file_name()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let dir = directory_scoped(parent, root, false)?;
    dir.unlink(name)?;
    dir.sync()?;
    Ok(())
}

pub(crate) fn durable(publication: Publication) -> Result<(), InstallError> {
    Ok(publication.require_durable()?)
}
pub(crate) fn normal_absolute(path: &Path) -> Result<(), InstallError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if !path.is_absolute()
        || path.parent().is_none()
        || bytes.contains(&0)
        || bytes.split(|b| *b == b'/').any(|s| s == b"." || s == b"..")
    {
        return Err(InstallError::Path(path.into()));
    }
    Ok(())
}
pub(crate) fn path_wire(path: &Path) -> Result<PathWire, InstallError> {
    Ok(PathWire::from_relative(
        &RelativePath::parse(path).map_err(provenant_records::PathWireError::from)?,
    )?)
}
#[derive(Clone, Copy)]
enum FilesystemOperation {
    Open,
    Publish,
    SyncLink,
}

// The callback surrounds one OS operation; callers retain the same traversal
// and publication path when tests inject a failure.
fn filesystem_operation<T>(
    directory: &Directory,
    name: &OsStr,
    bytes: Option<&[u8]>,
    kind: FilesystemOperation,
    operation: impl FnOnce() -> Result<T, FsError>,
) -> Result<T, FsError> {
    #[cfg(test)]
    return tests::filesystem_operation(directory, name, bytes, kind, operation);
    #[cfg(not(test))]
    {
        let _ = (directory, name, bytes, kind);
        operation()
    }
}

pub(crate) fn open_verified_directory(
    directory: &Directory,
    name: &OsStr,
) -> Result<Directory, FsError> {
    filesystem_operation(directory, name, None, FilesystemOperation::Open, || {
        directory.open_verified_directory(name)
    })
}

pub(crate) fn directory(path: &Path, create: bool) -> Result<Directory, InstallError> {
    normal_absolute(path)?;
    // Bootstrap absolute destinations without following any path component.
    // A selected path may have mount ancestors (e.g. a separately mounted
    // HOME or temporary release root). Re-anchor only a held, identity-checked
    // no-follow mount handle; never reopen an absolute path through aliases.
    let mut dir = Directory::root(true)?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        dir = match open_verified_directory(&dir, name) {
            Ok(next) => next,
            Err(error) if error.is_cross_device() => {
                let before = dir.metadata_at(name, false)?;
                let child = dir.open_directory(name)?;
                let opened = child.metadata()?;
                let after = dir.metadata_at(name, false)?;
                if before.kind != FileKind::Directory
                    || opened.kind != FileKind::Directory
                    || after.kind != FileKind::Directory
                    || !before.same_identity(&opened)
                    || !opened.same_identity(&after)
                {
                    return Err(FsError::RaceRefused { name: name.into() }.into());
                }
                child.into_anchor()?
            }
            Err(error) if create && error.is_not_found() => {
                match dir.mkdir(name, 0o700) {
                    Ok(()) => dir.sync()?,
                    Err(error) if error.is_exists() => {}
                    Err(error) => return Err(error.into()),
                }
                dir.open_verified_directory(name)?
            }
            Err(error) => return Err(error.into()),
        };
    }
    Ok(dir)
}

/// Open or create an absolute private directory tree without following path
/// components. Mount boundaries are re-anchored only after identity checks.
pub fn private_directory(path: &Path, create: bool) -> Result<Directory, InstallError> {
    directory(path, create)
}

pub(crate) fn directory_scoped(
    path: &Path,
    root: &Path,
    create: bool,
) -> Result<Directory, InstallError> {
    let Ok(tail) = path.strip_prefix(root) else {
        return directory(path, create);
    };
    let mut dir = directory(root, create)?;
    for part in tail.components() {
        let Component::Normal(name) = part else {
            return Err(InstallError::Path(path.into()));
        };
        dir = match open_verified_directory(&dir, name) {
            Ok(next) => next,
            Err(error) if create && error.is_not_found() => {
                match dir.mkdir(name, 0o700) {
                    Ok(()) => dir.sync()?,
                    Err(error) if error.is_exists() => {}
                    Err(error) => return Err(error.into()),
                }
                dir.open_verified_directory(name)?
            }
            Err(error) => return Err(error.into()),
        };
    }
    Ok(dir)
}

pub(crate) fn snapshot_scoped(path: &Path, root: &Path) -> Result<Option<Snapshot>, InstallError> {
    snapshot_scoped_inspected(path, root, None)
}
pub(crate) fn snapshot_scoped_inspected(
    path: &Path,
    root: &Path,
    evidence: Option<&mut InspectionEvidence>,
) -> Result<Option<Snapshot>, InstallError> {
    let parent = path
        .parent()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let dir = match directory_scoped(parent, root, false) {
        Ok(dir) => dir,
        Err(InstallError::Fs(error)) if error.is_not_found() => {
            if let Some(evidence) = evidence {
                evidence.observe(b"snapshot", path, None);
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    snapshot_at_inspected(path, &dir, evidence)
}

pub(crate) fn snapshot_below_inspected(
    path: &Path,
    root: &Path,
    anchor: &Directory,
    evidence: Option<&mut InspectionEvidence>,
) -> Result<Option<Snapshot>, InstallError> {
    let tail = path
        .strip_prefix(root)
        .map_err(|_| InstallError::Path(path.into()))?;
    let parent = tail
        .parent()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let mut held: Option<Directory> = None;
    for part in parent.components() {
        let Component::Normal(name) = part else {
            return Err(InstallError::Path(path.into()));
        };
        let next = held
            .as_ref()
            .unwrap_or(anchor)
            .open_verified_directory(name)?;
        held = Some(next);
    }
    snapshot_at_inspected(path, held.as_ref().unwrap_or(anchor), evidence)
}

pub(crate) fn snapshot(path: &Path) -> Result<Option<Snapshot>, InstallError> {
    snapshot_inspected(path, None)
}
pub(crate) fn snapshot_inspected(
    path: &Path,
    evidence: Option<&mut InspectionEvidence>,
) -> Result<Option<Snapshot>, InstallError> {
    let Some(parent) = path.parent() else {
        return Err(InstallError::Path(path.into()));
    };
    let dir = match directory(parent, false) {
        Ok(dir) => dir,
        Err(InstallError::Fs(error)) if error.is_not_found() => {
            if let Some(evidence) = evidence {
                evidence.observe(b"snapshot", path, None);
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    snapshot_at_inspected(path, &dir, evidence)
}
fn snapshot_at_inspected(
    path: &Path,
    dir: &Directory,
    mut evidence: Option<&mut InspectionEvidence>,
) -> Result<Option<Snapshot>, InstallError> {
    let parent = path
        .parent()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let name = path
        .file_name()
        .ok_or_else(|| InstallError::Path(path.into()))?;
    let metadata = match dir.metadata_at(name, false) {
        Ok(m) => m,
        Err(error) if error.is_not_found() => {
            if let Some(evidence) = evidence.as_deref_mut() {
                evidence.observe(b"snapshot", path, None);
            }
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(evidence) = evidence.as_deref_mut() {
        evidence.metadata(path, metadata);
    }
    let limit = if Path::new(name)
        .extension()
        .is_some_and(|ext| matches!(ext.to_str(), Some("json" | "jsonc" | "toml" | "md")))
    {
        Limits::CONFIG.max_bytes
    } else {
        FILE_LIMIT
    };
    if metadata.kind == FileKind::Regular && metadata.size > limit {
        return Err(FsError::TooLarge { limit }.into());
    }
    let value = match metadata.kind {
        FileKind::Regular => {
            let bytes = dir.read_stable(name, limit).map_err(|error| match error {
                FsError::RaceRefused { .. } => InstallError::Drift(path.into()),
                FsError::ReadIo { source, .. } => InstallError::Fs(FsError::Io {
                    operation: "read snapshot",
                    path: path.into(),
                    source,
                }),
                other => InstallError::Fs(other),
            })?;
            if dir.metadata_at(name, false)? != metadata {
                return Err(InstallError::Drift(path.into()));
            }
            if let Some(evidence) = evidence.as_deref_mut() {
                evidence.observe(b"file", path, Some(&bytes));
            }
            Value::File {
                bytes,
                mode: u64::from(metadata.mode & 0o7777),
            }
        }
        FileKind::Symlink => {
            let target = dir.read_link(name)?;
            if let Some(evidence) = evidence {
                evidence.observe(b"link", path, Some(target.as_os_str().as_encoded_bytes()));
            }
            let absolute = if target.is_absolute() {
                target
            } else {
                parent.join(target)
            };
            let mut normal = PathBuf::new();
            for part in absolute.components() {
                match part {
                    Component::ParentDir => {
                        normal.pop();
                    }
                    Component::CurDir => {}
                    other => normal.push(other.as_os_str()),
                }
            }
            Value::Link(normal)
        }
        _ => Value::Other,
    };
    if dir.metadata_at(name, false)? != metadata {
        return Err(InstallError::Drift(path.into()));
    }
    Ok(Some(Snapshot { value, metadata }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallFinding {
    pub rule: String,
    pub path: AbsolutePath,
    /// What the rule names beyond the path, such as the setting in conflict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
impl InstallFinding {
    /// Source-backed native limits are informative warnings, not install drift.
    pub fn is_advisory(&self) -> bool {
        self.rule == crate::NATIVE_CAPABILITY_UNAVAILABLE
    }
}
pub(crate) fn read_receipt(targets: &Targets) -> Result<Option<InstallReceipt>, InstallError> {
    Ok(read_receipt_inspected(targets, None)?.map(|decoded| decoded.receipt))
}
/// Validated stable binary path from a current install receipt.
pub fn installed_binary(targets: &Targets) -> Result<Option<PathBuf>, InstallError> {
    read_receipt_inspected(targets, None)?
        .filter(|decoded| !decoded.stale.iter().any(|entry| entry.selector == "binary"))
        .map(|decoded| {
            Ok(decoded
                .receipt
                .bin_dir
                .to_path_buf()?
                .join(crate::STABLE_BINARY_NAME))
        })
        .transpose()
}
/// The recorded targets uninstall of `targets` selects, and every recorded
/// target. Shared entries go only when the two match.
fn uninstall_selection(
    receipt: &InstallReceipt,
    targets: &Targets,
) -> Result<(BTreeSet<TargetId>, BTreeSet<TargetId>), InstallError> {
    let mut registered = BTreeSet::new();
    let mut selected = BTreeSet::new();
    for recorded in &receipt.harness_targets {
        let id = recorded_id(recorded)?;
        if targets.harnesses.iter().any(|target| {
            target.harness == recorded.harness
                && (!targets.environment_homes.contains(&target.harness) || target.id() == id)
        }) {
            selected.insert(id.clone());
        }
        registered.insert(id);
    }
    Ok((selected, registered))
}
fn read_receipt_inspected(
    targets: &Targets,
    evidence: Option<&mut InspectionEvidence>,
) -> Result<Option<Decoded>, InstallError> {
    let path = targets.roots.state.as_path().join("install/receipt.json");
    match snapshot_scoped_inspected(&path, targets.roots.state.as_path(), evidence)? {
        None => Ok(None),
        Some(Snapshot {
            value: Value::File { bytes, mode: 0o600 },
            ..
        }) => Ok(Some(decode_receipt(&bytes, targets)?)),
        Some(_) => Err(InstallError::Conflict(path)),
    }
}
#[derive(Debug)]
struct Decoded {
    receipt: InstallReceipt,
    moved: Option<PathBuf>,
    stale: Vec<OwnedEntry>,
    stale_targets: BTreeSet<TargetId>,
}
impl Decoded {
    fn findings(&self) -> Result<Vec<InstallFinding>, InstallError> {
        let mut findings = Vec::new();
        if let Some(old_state) = &self.moved {
            findings.push(InstallFinding {
                rule: "state_root_moved".into(),
                detail: None,
                path: AbsolutePath::new(old_state)?,
            });
        }
        findings.extend(self.stale.iter().map(|entry| InstallFinding {
            rule: "relocated_stale_entry".into(),
            detail: None,
            path: entry.path.clone(),
        }));
        Ok(findings)
    }
}
/// The receipt's shape and recorded release root, without comparing them with
/// any caller-supplied home.
fn decode_receipt_shape(bytes: &[u8]) -> Result<(InstallReceipt, PathBuf), InstallError> {
    let receipt: InstallReceipt =
        provenant_records::decode(bytes, Limits::CONFIG).map_err(InstallError::ReceiptDecode)?;
    if receipt.schema_version != provenant_records::INSTALL_RECEIPT_SCHEMA_VERSION {
        return Err(InstallError::Manifest("unsupported receipt schema version"));
    }
    normal_absolute(&receipt.bin_dir.to_path_buf()?)?;
    let mut harnesses = BTreeSet::new();
    for harness in &receipt.harnesses {
        if !harnesses.insert(*harness) {
            return Err(InstallError::Manifest("duplicate receipt harness"));
        }
    }
    let mut target_harnesses = BTreeSet::new();
    let mut target_ids = BTreeSet::new();
    for target in &receipt.harness_targets {
        target_harnesses.insert(target.harness);
        if !target_ids.insert(recorded_id(target)?) {
            return Err(InstallError::Manifest("duplicate receipt target"));
        }
        normal_absolute(&target.skills_dir.to_path_buf()?)?;
        normal_absolute(&target.config_file.to_path_buf()?)?;
        if let Some(path) = &target.hook_file {
            normal_absolute(&path.to_path_buf()?)?;
        }
        if let Some(path) = &target.instruction_file {
            normal_absolute(&path.to_path_buf()?)?;
        }
    }
    if harnesses != target_harnesses {
        return Err(InstallError::Manifest(
            "receipt harness targets do not match harnesses",
        ));
    }
    distinct_target_paths(receipt.harness_targets.iter())
        .map_err(|_| InstallError::Manifest("receipt targets share a path"))?;
    let binaries: Vec<_> = receipt
        .entries
        .iter()
        .filter(|entry| entry.selector == "binary" && entry.harness.is_none())
        .collect();
    let [binary] = binaries.as_slice() else {
        return Err(InstallError::Manifest("receipt requires one binary entry"));
    };
    let old_state = match &binary.expected {
        OwnedValue::Link { target, .. } => {
            let target = target.to_path_buf()?;
            let root = target
                .ancestors()
                .nth(4)
                .filter(|root| {
                    target
                        == release_root(root, receipt.source_digest)
                            .join("bin")
                            .join(crate::STABLE_BINARY_NAME)
                })
                .ok_or(InstallError::Manifest(
                    "receipt entry outside resolved targets",
                ))?;
            normal_absolute(root)?;
            root.to_path_buf()
        }
        _ => {
            return Err(InstallError::Manifest(
                "receipt entry outside resolved targets",
            ));
        }
    };
    Ok((receipt, old_state))
}

/// Validate a receipt against its own recorded roots. Checks use this before
/// they can build targets, so no caller home decides which entries are current.
fn decode_recorded_receipt(
    bytes: &[u8],
    state_root: &Path,
) -> Result<InstallReceipt, InstallError> {
    let (receipt, _) = decode_receipt_shape(bytes)?;
    let shared = receipt
        .entries
        .iter()
        .find(|entry| entry.selector == "shared-instruction")
        .map(|entry| entry.path.to_path_buf())
        .transpose()?
        .unwrap_or_else(|| state_root.join("instructions"));
    let mut paths = BTreeSet::new();
    for entry in &receipt.entries {
        let path = entry.path.to_path_buf()?;
        if !paths.insert((path, entry.selector.clone())) {
            return Err(InstallError::Manifest("duplicate receipt path"));
        }
        if !permitted_entry(entry, &receipt, state_root, &shared)? {
            return Err(InstallError::Manifest(
                "receipt entry outside resolved targets",
            ));
        }
    }
    Ok(receipt)
}

fn decode_receipt(bytes: &[u8], targets: &Targets) -> Result<Decoded, InstallError> {
    let state_root = targets.roots.state.as_path();
    let (mut receipt, old_state) = decode_receipt_shape(bytes)?;
    let moved = (old_state != state_root).then_some(old_state);
    let home =
        provenant_os::fs::canonicalize(&targets.home).unwrap_or_else(|_| targets.home.clone());
    let bin_dir = receipt.bin_dir.to_path_buf()?;
    let before_tail = |path: &Path, tail: &Path| {
        path.ancestors()
            .nth(tail.components().count())
            .filter(|old| old.join(tail) == path)
            .map(Path::to_path_buf)
    };
    // Current config may still name the old home, and uninstall cannot repeat
    // an install's --bin-dir flag. Try recorded defaults independently too.
    let mut old_homes = vec![
        targets
            .bin_dir
            .strip_prefix(&home)
            .ok()
            .filter(|tail| !tail.as_os_str().is_empty())
            .and_then(|tail| before_tail(&bin_dir, tail)),
        before_tail(&bin_dir, Path::new(".local/bin")),
        moved
            .as_deref()
            .and_then(|root| before_tail(root, Path::new(provenant_core::DEFAULT_STATE_SUFFIX))),
    ];
    let defaults = Targets::new(
        targets.roots.clone(),
        &home,
        &receipt.harnesses,
        targets.policy.clone(),
    );
    for recorded in &receipt.harness_targets {
        let Some(default) = defaults
            .harnesses
            .iter()
            .find(|default| default.harness == recorded.harness)
        else {
            continue;
        };
        if let Ok(tail) = default.skills_dir.strip_prefix(&home) {
            old_homes.push(before_tail(&recorded.skills_dir.to_path_buf()?, tail));
        }
    }
    // A coincidental suffix match within HOME (or above it) is not a rename.
    let separate_home = |old: &Path| {
        !old.starts_with(&home)
            && !home.starts_with(old)
            && !old.starts_with(&targets.home)
            && !targets.home.starts_with(old)
    };
    let old_home = old_homes.iter().flatten().find(|old| separate_home(old));
    let mut stale_targets = BTreeSet::new();
    for target in &receipt.harness_targets {
        let target_paths = [
            Some(&target.skills_dir),
            Some(&target.config_file),
            target.hook_file.as_ref(),
            target.instruction_file.as_ref(),
        ];
        for path in target_paths.into_iter().flatten() {
            let path = path.to_path_buf()?;
            if old_home.is_some_and(|old| path.starts_with(old) && !path.starts_with(&home)) {
                stale_targets.insert(recorded_id(target)?);
                break;
            }
        }
    }
    let mut paths = BTreeSet::new();
    let mut entries = Vec::new();
    let mut stale = Vec::new();
    for entry in &receipt.entries {
        let path = entry.path.to_path_buf()?;
        if !paths.insert((path.clone(), entry.selector.clone())) {
            return Err(InstallError::Manifest("duplicate receipt path"));
        }
        let shared = entry.selector == "shared-instruction";
        let permitted = permitted_entry(entry, &receipt, state_root, &targets.shared_instruction)?;
        let permitted_moved = !permitted
            && moved
                .as_deref()
                .map(|root| permitted_entry(entry, &receipt, root, &targets.shared_instruction))
                .transpose()?
                .unwrap_or(false);
        if !permitted && !shared && !permitted_moved {
            return Err(InstallError::Manifest(
                "receipt entry outside resolved targets",
            ));
        }
        // An entry owned under a former state root or home is stale, never a
        // schema error: the old paths are left for manual cleanup.
        if !permitted
            || old_home.is_some_and(|old| path.starts_with(old) && !path.starts_with(&home))
        {
            stale.push(entry.clone());
        } else {
            entries.push(entry.clone());
        }
    }
    receipt.entries = entries;
    Ok(Decoded {
        receipt,
        moved,
        stale,
        stale_targets,
    })
}
/// Recorded targets never share a destination, so each entry has one owner.
fn distinct_target_paths<'a>(
    targets: impl Iterator<Item = &'a ResolvedHarnessTarget>,
) -> Result<(), InstallError> {
    let mut seen = BTreeSet::new();
    for target in targets {
        let instruction = target
            .instruction_file
            .as_ref()
            .map(AbsolutePath::to_path_buf)
            .transpose()?;
        let paths = [
            Some(target.skills_dir.to_path_buf()?),
            Some(target.config_file.to_path_buf()?),
            target
                .hook_file
                .as_ref()
                .map(AbsolutePath::to_path_buf)
                .transpose()?,
            instruction,
        ];
        for path in paths.into_iter().flatten() {
            if !seen.insert(path.clone()) {
                return Err(InstallError::Conflict(path));
            }
        }
    }
    Ok(())
}
fn asset_target(target: &Path, state_root: &Path, expected_tail: &Path) -> bool {
    let releases = state_root.join("releases");
    let Ok(relative) = target.strip_prefix(&releases) else {
        return false;
    };
    let mut components = relative.components();
    let Some(Component::Normal(digest)) = components.next() else {
        return false;
    };
    if digest
        .to_str()
        .is_none_or(|text| provenant_records::SourceDigest::parse(text).is_err())
    {
        return false;
    }
    let mut tail = PathBuf::new();
    for part in components {
        tail.push(part.as_os_str());
    }
    tail == expected_tail
}
fn permitted_entry(
    entry: &OwnedEntry,
    receipt: &InstallReceipt,
    state_root: &Path,
    shared: &Path,
) -> Result<bool, InstallError> {
    let path = entry.path.to_path_buf()?;
    normal_absolute(&path)?;
    if entry.harness.is_none() {
        if entry.selector == "shared-instruction" {
            return Ok(
                path.parent() == shared.parent() && instruction_link(entry, &path, state_root)
            );
        }
        if matches!(
            entry.selector.as_str(),
            "peer-agent" | "tick-agent" | "tick-service"
        ) {
            let expected_path = match entry.selector.as_str() {
                "peer-agent" => peer_agent_plist(state_root),
                "tick-agent" => {
                    let path = entry.path.to_path_buf()?;
                    [tick_agent_plist(state_root), tick_timer_path(state_root)]
                        .into_iter()
                        .find(|expected| expected.as_ref() == Some(&path))
                        .flatten()
                }
                "tick-service" => tick_service_path(state_root),
                _ => None,
            };
            return Ok(expected_path.as_ref() == Some(&path)
                && matches!(
                    entry.expected,
                    OwnedValue::File {
                        mode: 0o600 | 0o644,
                        ..
                    }
                ));
        }
        let binary = receipt
            .bin_dir
            .to_path_buf()?
            .join(crate::STABLE_BINARY_NAME);
        let expected_target = release_root(state_root, receipt.source_digest)
            .join("bin")
            .join(crate::STABLE_BINARY_NAME);
        return Ok(entry.selector == "binary"
            && path == binary
            && matches!(
                &entry.expected,
                OwnedValue::Link { target, .. }
                    if target.to_path_buf()? == expected_target
            ));
    }
    Ok(entry_owner(entry, receipt, state_root)?.is_some())
}
/// The recorded target that owns a harness entry; `None` for shared entries.
pub(crate) fn entry_owner(
    entry: &OwnedEntry,
    receipt: &InstallReceipt,
    state_root: &Path,
) -> Result<Option<TargetId>, InstallError> {
    for target in &receipt.harness_targets {
        if Some(target.harness) == entry.harness && permitted_for(entry, target, state_root)? {
            return Ok(Some(recorded_id(target)?));
        }
    }
    Ok(None)
}
fn permitted_for(
    entry: &OwnedEntry,
    target: &ResolvedHarnessTarget,
    state_root: &Path,
) -> Result<bool, InstallError> {
    let path = entry.path.to_path_buf()?;
    if entry.selector == "hook-plugin" {
        let plugin_target = entry.harness == Some(target.harness)
            && target.hook_file.as_ref() == Some(&entry.path)
            && target.harness.spec().install.is_some_and(|install| {
                matches!(install.hook_protocol, Some(HookProtocol::OpenCodePlugin))
            });
        return Ok(plugin_target && matches!(entry.expected, OwnedValue::File { .. }));
    }
    if matches!(entry.expected, OwnedValue::Selector { .. }) {
        return crate::harness::permitted_selector(entry, target);
    }
    let skills_dir = target.skills_dir.to_path_buf()?;
    if entry.selector == "skill"
        && path.parent() == Some(skills_dir.as_path())
        && path.file_name().is_some_and(|name| {
            matches!(
                &entry.expected,
                OwnedValue::Link { target, .. }
                    if target.to_path_buf().is_ok_and(|link| {
                        asset_target(
                            &link,
                            state_root,
                            &Path::new("skills").join(name),
                        ) || asset_target(&link, state_root, &Path::new("library").join(name))
                    })
            )
        })
    {
        return Ok(true);
    }
    if entry.selector == "instruction"
        && let Some(instruction) = &target.instruction_file
    {
        let instruction = instruction.to_path_buf()?;
        return Ok(if path == instruction {
            links_to(entry, state_root, Path::new(INSTRUCTION_ASSET))
        } else {
            path.parent() == instruction.parent() && instruction_link(entry, &path, state_root)
        });
    }
    Ok(false)
}
fn links_to(entry: &OwnedEntry, state_root: &Path, asset: &Path) -> bool {
    matches!(
        &entry.expected,
        OwnedValue::Link { target, .. }
            if target.to_path_buf().is_ok_and(|link| asset_target(&link, state_root, asset))
    )
}
/// Whether `entry` links `path` to the release instructions asset of the same
/// name. It admits an asset a later release retired, so an upgrade removes it.
fn instruction_link(entry: &OwnedEntry, path: &Path, state_root: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| links_to(entry, state_root, &Path::new("instructions").join(name)))
}
/// Complete findings plus the bytes, metadata, links, absence and inventory
/// actually inspected. No locks, repair, extra filesystem reads or state writes.
#[derive(Debug)]
pub struct InstallInspection {
    pub error: Option<InstallError>,
    pub findings: Vec<InstallFinding>,
    pub input_digest: FileDigest,
}

pub fn inspect_install(
    targets: &Targets,
    source: Option<&Release>,
    target: &str,
    smoke: &dyn ReleaseSmoke,
    cancel: &CancelToken,
) -> Result<InstallInspection, InstallError> {
    let mut evidence = InspectionEvidence::default();
    if let Some(source) = source {
        evidence.observe(
            b"source-manifest",
            &source.source,
            Some(&source.manifest_bytes),
        );
        for (path, (bytes, mode)) in &source.files {
            let path = source.source.join(path);
            evidence.observe(b"source-file", &path, Some(bytes));
            evidence.observe(b"source-mode", &path, Some(&mode.to_be_bytes()));
        }
    }
    let (findings, error) =
        match check_install_inspected(targets, source, target, smoke, cancel, &mut evidence) {
            Ok(findings) => (findings, None),
            Err(
                error @ (InstallError::Decode(_)
                | InstallError::Manifest(_)
                | InstallError::Tampered(_)
                | InstallError::Conflict(_)
                | InstallError::Platform
                | InstallError::Path(_)
                | InstallError::InvalidConfig(_)
                | InstallError::ConfigFile(_)
                | InstallError::ReceiptDecode(_)
                | InstallError::Config(_)),
            ) => (Vec::new(), Some(error)),
            Err(error) => return Err(error),
        };
    Ok(InstallInspection {
        error,
        findings,
        input_digest: evidence.finish(),
    })
}

fn check_install_inspected(
    targets: &Targets,
    source: Option<&Release>,
    target: &str,
    smoke: &dyn ReleaseSmoke,
    cancel: &CancelToken,
    evidence: &mut InspectionEvidence,
) -> Result<Vec<InstallFinding>, InstallError> {
    let state_root = targets.roots.state.as_path();
    let receipt_path = state_root.join("install/receipt.json");
    let Some(decoded) = read_receipt_inspected(targets, Some(evidence))? else {
        let mut findings = vec![InstallFinding {
            rule: "missing_receipt".into(),
            detail: None,
            path: AbsolutePath::new(&receipt_path)?,
        }];
        findings.extend(crate::harness::capability_findings(targets)?);
        return Ok(findings);
    };
    let mut findings = decoded.findings()?;
    findings.extend(crate::harness::capability_findings(targets)?);
    let stale_binary = decoded.stale.iter().any(|entry| entry.selector == "binary");
    let stale_targets = decoded.stale_targets;
    let receipt = decoded.receipt;
    let release_path = release_root(state_root, receipt.source_digest);
    let release =
        match Release::read_scoped_inspected(&release_path, target, state_root, Some(evidence)) {
            Ok(release) => {
                crate::release::verify_binary_identity(&release, smoke, cancel)?;
                if release.manifest.source_digest == receipt.source_digest
                    && release.manifest.target == receipt.target
                    && release.manifest.toolchain == receipt.toolchain
                    && release.manifest.asset_digest == receipt.asset_digest
                    && CanonicalV1::file_digest(&release.manifest_bytes) == receipt.manifest_digest
                {
                    let expected = OwnedValue::Link {
                        extra: Default::default(),
                        target: AbsolutePath::new(
                            &release_path.join("bin").join(crate::STABLE_BINARY_NAME),
                        )?,
                    };
                    if !stale_binary
                        && !receipt.entries.iter().any(|entry| {
                            entry.selector == "binary"
                                && entry.harness.is_none()
                                && entry.expected == expected
                        })
                    {
                        return Err(InstallError::Manifest(
                            "receipt binary differs from release",
                        ));
                    }
                } else {
                    findings.push(InstallFinding {
                        rule: "release_drift".into(),
                        detail: None,
                        path: AbsolutePath::new(&release_path)?,
                    });
                }
                Some(release)
            }
            Err(InstallError::Tampered(_)) | Err(InstallError::Manifest(_)) => {
                findings.push(InstallFinding {
                    rule: "release_drift".into(),
                    detail: None,
                    path: AbsolutePath::new(&release_path)?,
                });
                None
            }
            Err(InstallError::Fs(error)) if error.is_not_found() => {
                findings.push(InstallFinding {
                    rule: "missing_release".into(),
                    detail: None,
                    path: AbsolutePath::new(&release_path)?,
                });
                None
            }
            Err(error) => return Err(error),
        };
    if let Some(release) = &release {
        findings.extend(shared_instruction_findings(release, targets, evidence)?);
    }
    let asset = Path::new(INSTRUCTION_ASSET);
    let shared = release
        .as_ref()
        .filter(|release| release.files.contains_key(asset))
        .map(|_| targets.shared_instruction.clone());
    findings.extend(owned_entry_drift(
        &receipt,
        state_root,
        evidence,
        &targets.shared_instruction,
        shared.as_deref(),
    )?);
    if let Some(source) = source {
        crate::release::verify_binary_identity(source, smoke, cancel)?;
        if source.manifest.source_digest != receipt.source_digest
            || source.manifest.asset_digest != receipt.asset_digest
            || source.manifest.target != receipt.target
            || source.manifest.toolchain != receipt.toolchain
            || CanonicalV1::file_digest(&source.manifest_bytes) != receipt.manifest_digest
        {
            findings.push(InstallFinding {
                rule: "source_digest".into(),
                detail: None,
                path: AbsolutePath::new(&receipt_path)?,
            });
        }
    }
    findings.extend(crate::account_sync::findings(
        &receipt,
        &stale_targets,
        targets,
        evidence,
    )?);
    Ok(findings)
}

fn owned_entry_drift(
    receipt: &InstallReceipt,
    state_root: &Path,
    evidence: &mut InspectionEvidence,
    shared_path: &Path,
    shared: Option<&Path>,
) -> Result<Vec<InstallFinding>, InstallError> {
    let mut findings = Vec::new();
    for entry in &receipt.entries {
        if !permitted_entry(entry, receipt, state_root, shared_path)? {
            return Err(InstallError::Conflict(entry.path.to_path_buf()?));
        }
        let path = entry.path.to_path_buf()?;
        // The shared instructions file is reported by its own rules, with the
        // repair command in the message.
        if shared.is_some_and(|shared| path == shared) {
            continue;
        }
        let current = snapshot_scoped_inspected(&path, state_root, Some(&mut *evidence))?;
        let matches = match &current {
            Some(current) => crate::harness::entry_matches(&current.value, entry)?,
            None => false,
        };
        if !matches {
            findings.push(InstallFinding {
                rule: "owned_entry_drift".into(),
                detail: None,
                path: entry.path.clone(),
            });
        }
    }
    Ok(findings)
}

/// Whether a link target names any release's shared instructions asset,
/// including one behind a relocated state root.
fn shared_instructions_link(target: &Path) -> bool {
    let Some(digest_directory) = target.parent().and_then(Path::parent) else {
        return false;
    };
    let Some(releases_directory) = digest_directory.parent() else {
        return false;
    };
    target.ends_with(Path::new(INSTRUCTION_ASSET))
        && releases_directory.file_name() == Some(OsStr::new("releases"))
        && digest_directory
            .file_name()
            .is_some_and(|digest| !digest.is_empty())
}

/// The shared global instructions file: doctor reports anything that is not
/// the current release's link or its equal bytes. A release without shared
/// instructions shares nothing.
fn shared_instruction_findings(
    release: &Release,
    targets: &Targets,
    evidence: &mut InspectionEvidence,
) -> Result<Vec<InstallFinding>, InstallError> {
    let asset = Path::new(INSTRUCTION_ASSET);
    let Some((bytes, _)) = release.files.get(asset) else {
        return Ok(Vec::new());
    };
    let path = targets.shared_instruction.clone();
    let current = snapshot_scoped_inspected(&path, targets.roots.state.as_path(), Some(evidence))?;
    let Some(current) = current else {
        return Ok(vec![InstallFinding {
            rule: "missing_shared_instructions".into(),
            detail: None,
            path: AbsolutePath::new(&path)?,
        }]);
    };
    let state_root = targets.roots.state.as_path();
    let wanted = release_root(state_root, release.manifest.source_digest).join(asset);
    let rule = match &current.value {
        Value::Link(target) if target == &wanted => return Ok(Vec::new()),
        Value::Link(target) if shared_instructions_link(target) => "stale_shared_instructions",
        Value::File { bytes: file, .. } if file == bytes => return Ok(Vec::new()),
        _ => "unmanaged_shared_instructions",
    };
    Ok(vec![InstallFinding {
        rule: rule.into(),
        detail: None,
        path: AbsolutePath::new(&path)?,
    }])
}

/// How one registered account directory compares with the installed release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    /// No install receipt exists, so there is nothing to keep in sync.
    NotInstalled,
    MissingDirectory,
    /// Registered, but install has never reached the directory.
    Unsynced,
    Drift,
    Synced,
}
#[derive(Debug, Clone, Serialize)]
pub struct AccountStatus {
    pub harness: Harness,
    pub label: String,
    pub home: AbsolutePath,
    pub state: AccountState,
    /// Findings inside this account's directory; each names the drifted path.
    pub findings: Vec<InstallFinding>,
}

/// Per-account sync state from the receipt and the files it owns. Unlike
/// `inspect_install`, it does not run the installed binary or read the release.
pub fn inspect_accounts(targets: &Targets) -> Result<Vec<AccountStatus>, InstallError> {
    let state_root = targets.roots.state.as_path();
    let mut evidence = InspectionEvidence::default();
    let decoded = read_receipt_inspected(targets, Some(&mut evidence))?;
    let findings = match &decoded {
        Some(decoded) => {
            let mut findings = owned_entry_drift(
                &decoded.receipt,
                state_root,
                &mut evidence,
                &targets.shared_instruction,
                None,
            )?;
            findings.extend(crate::account_sync::findings(
                &decoded.receipt,
                &decoded.stale_targets,
                targets,
                &mut evidence,
            )?);
            findings
        }
        None => Vec::new(),
    };
    let mut statuses = Vec::new();
    // A finding belongs to the account whose directory is its longest prefix,
    // as `check install` attributes it, so nested directories do not both claim it.
    let owner = |path: &Path| {
        targets
            .accounts
            .iter()
            .filter(|account| path.starts_with(&account.home))
            .max_by_key(|account| account.home.components().count())
    };
    for account in &targets.accounts {
        let findings: Vec<_> = findings
            .iter()
            .filter(|finding| {
                finding.path.to_path_buf().is_ok_and(|path| {
                    owner(&path).is_some_and(|found| std::ptr::eq(found, account))
                })
            })
            .cloned()
            .collect();
        let has = |rule: &str| findings.iter().any(|finding| finding.rule == rule);
        let state = if decoded.is_none() {
            AccountState::NotInstalled
        } else if has("missing_account_directory") || has("unusable_account_directory") {
            AccountState::MissingDirectory
        } else if has("unsynced_account") {
            AccountState::Unsynced
        } else if findings.is_empty() {
            AccountState::Synced
        } else {
            AccountState::Drift
        };
        statuses.push(AccountStatus {
            harness: account.harness,
            label: account.label.clone(),
            home: AbsolutePath::new(&account.home)?,
            state,
            findings,
        });
    }
    Ok(statuses)
}

/// Removes unchanged entries of the selected recorded targets, preserves user
/// edits, and forgets those targets in the receipt. A harness whose home came
/// from the environment selects only its matching recorded target; otherwise
/// every recorded target of the harness is selected. State and the stable
/// command remain installed.
fn not_installed(
    receipt_path: &Path,
    mut findings: Vec<InstallFinding>,
    reporter: &mut dyn InstallReporter,
) -> Result<InstallOutcome, InstallError> {
    reporter.preview(&[]).map_err(InstallError::Preview)?;
    findings.insert(
        0,
        InstallFinding {
            rule: "not_installed".into(),
            detail: None,
            path: AbsolutePath::new(receipt_path)?,
        },
    );
    reporter
        .findings(&findings)
        .map_err(InstallError::Preview)?;
    Ok(InstallOutcome {
        findings,
        actions: Vec::new(),
        manual_includes: Vec::new(),
        dry_run: false,
        already_installed: false,
    })
}

pub fn uninstall(
    targets: &Targets,
    context: &InstallContext<'_>,
    reporter: &mut dyn InstallReporter,
) -> Result<InstallOutcome, InstallError> {
    targets.validate()?;

    let state_root = targets.roots.state.as_path();
    let snapshot = |path: &Path| snapshot_scoped(path, targets.roots.state.as_path());
    let receipt_path = state_root.join("install/receipt.json");
    let before_receipt = snapshot(&receipt_path)?;
    let Some(decoded) = read_receipt_inspected(targets, None)? else {
        return not_installed(&receipt_path, Vec::new(), reporter);
    };
    let mut findings = decoded.findings()?;
    let Decoded {
        mut receipt,
        moved,
        stale,
        stale_targets: _,
    } = decoded;
    let (selected, registered) = uninstall_selection(&receipt, targets)?;
    if selected.is_empty() {
        return not_installed(&receipt_path, findings, reporter);
    }
    let mut owners = Vec::with_capacity(receipt.entries.len());
    for entry in &receipt.entries {
        owners.push(entry_owner(entry, &receipt, state_root)?);
    }
    let removed = |entry: &OwnedEntry, owner: &Option<TargetId>| {
        owner.as_ref().is_some_and(|id| selected.contains(id))
            || (matches!(
                entry.selector.as_str(),
                "peer-agent" | "tick-agent" | "tick-service" | "shared-instruction"
            ) && selected == registered)
    };

    let mut removals = Vec::new();
    let mut actions = Vec::new();
    let mut selector_files = BTreeMap::new();
    for (entry, owner) in receipt.entries.iter().zip(&owners) {
        if !removed(entry, owner) {
            continue;
        }
        if !permitted_entry(entry, &receipt, state_root, &targets.shared_instruction)? {
            return Err(InstallError::Conflict(entry.path.to_path_buf()?));
        }
        let path = entry.path.to_path_buf()?;
        if matches!(entry.expected, OwnedValue::Selector { .. }) {
            let before = snapshot(&path)?;
            if let Some(before) = before {
                let current = selector_files.get(&path).unwrap_or(&before.value);
                if let Some((value, edits)) = crate::harness::remove_selector(current, entry)? {
                    if let Some(action) = actions
                        .iter_mut()
                        .find(|a: &&mut Action| a.path == entry.path)
                    {
                        action.after = Some(owned(&value)?);
                        action.edits.extend(edits);
                    } else {
                        actions.push(Action {
                            path: entry.path.clone(),
                            disposition: Disposition::Replace,
                            selector: "config".into(),
                            before: Some(owned(&before.value)?),
                            after: Some(owned(&value)?),
                            identity: identity(&Some(before.clone())),
                            edits,
                        });
                        removals.push((path.clone(), Some(before)));
                    }
                    selector_files.insert(path, value);
                } else {
                    findings.push(InstallFinding {
                        rule: "relinquished_modified_entry".into(),
                        detail: None,
                        path: entry.path.clone(),
                    });
                }
            }
            continue;
        }
        let before = snapshot(&path)?;
        // A deleted plist can still have a loaded service. Keep its stop in the
        // same locked, retryable removal path as an unchanged recorded plist.
        if before.is_none() && !scheduler_entry(&entry.selector) && entry.selector != "peer-agent" {
            continue;
        }
        if before
            .as_ref()
            .is_none_or(|current| matches_owned(&current.value, &entry.expected))
        {
            actions.push(Action {
                path: entry.path.clone(),
                disposition: Disposition::Remove,
                selector: entry.selector.clone(),
                before: before.as_ref().map(|_| entry.expected.clone()),
                after: None,
                identity: identity(&before),
                edits: Vec::new(),
            });
            removals.push((path, before));
        } else {
            findings.push(InstallFinding {
                rule: "relinquished_modified_entry".into(),
                detail: None,
                path: entry.path.clone(),
            });
        }
    }

    let mut owners = owners.iter();
    receipt
        .entries
        .retain(|entry| owners.next().is_none_or(|owner| !removed(entry, owner)));
    for entry in stale {
        let owner = entry_owner(&entry, &receipt, moved.as_deref().unwrap_or(state_root))?;
        if !owner.as_ref().is_some_and(|id| selected.contains(id))
            && !(entry.selector == "peer-agent" && selected == registered)
        {
            receipt.entries.push(entry);
        }
    }
    receipt
        .harness_targets
        .retain(|target| recorded_id(target).is_ok_and(|id| !selected.contains(&id)));
    let remaining: BTreeSet<_> = receipt
        .harness_targets
        .iter()
        .map(|target| target.harness)
        .collect();
    receipt
        .harnesses
        .retain(|harness| remaining.contains(harness));
    let receipt_bytes = provenant_records::encode(&receipt)?;
    actions.push(Action {
        path: AbsolutePath::new(&receipt_path)?,
        disposition: Disposition::Replace,
        selector: "receipt".into(),
        before: before_receipt
            .as_ref()
            .and_then(|snapshot| owned(&snapshot.value).ok()),
        after: Some(OwnedValue::File {
            extra: Default::default(),
            digest: CanonicalV1::file_digest(&receipt_bytes),
            mode: 0o600,
        }),
        identity: identity(&before_receipt),
        edits: Vec::new(),
    });

    for (path, _) in &removals {
        validate_removal(path, targets, None)?;
    }
    reporter.preview(&actions).map_err(InstallError::Preview)?;
    reporter
        .findings(&findings)
        .map_err(InstallError::Preview)?;
    let install_dir = directory_scoped(&state_root.join("install"), state_root, false)?;
    let _lock = install_dir.lock(
        OsStr::new("install.lock"),
        LockMode::Exclusive,
        context.budget,
        context.cancel,
        context.clock,
    )?;
    recheck(&receipt_path, &before_receipt, state_root)?;
    for (path, before) in &removals {
        recheck(path, before, state_root)?;
    }

    let mut completed = Vec::new();
    for (index, (path, before)) in removals.iter().enumerate() {
        let result = (|| {
            if context.cancel.is_cancelled() {
                return Err(InstallError::Fs(FsError::Cancelled { path: path.clone() }));
            }
            recheck(path, before, state_root)?;
            if let Some(value) = selector_files.get(path) {
                publish(path, value, true, state_root)
            } else {
                reporter
                    .before_remove(&actions[index])
                    .map_err(InstallError::Preview)?;
                recheck(path, before, state_root)?;
                if before.is_some() {
                    remove_entry(path, state_root)
                } else {
                    Ok(())
                }
            }
        })();
        if let Err(source) = result {
            return Err(InstallError::Partial {
                completed,
                remaining: actions.iter().skip(index).cloned().collect(),
                source: Box::new(source),
            });
        }
        completed.push(actions[index].clone());
    }
    let result = recheck(&receipt_path, &before_receipt, state_root).and_then(|()| {
        publish(
            &receipt_path,
            &Value::File {
                bytes: receipt_bytes,
                mode: 0o600,
            },
            true,
            state_root,
        )
    });
    if let Err(source) = result {
        return Err(InstallError::Partial {
            completed,
            remaining: actions.last().cloned().into_iter().collect(),
            source: Box::new(source),
        });
    }
    if let Some(receipt_action) = actions.last() {
        completed.push(receipt_action.clone());
    }
    Ok(InstallOutcome {
        actions: completed,
        findings,
        manual_includes: Vec::new(),
        dry_run: false,
        already_installed: false,
    })
}

#[cfg(test)]
#[path = "managed_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
mod unit_dir_tests {
    use super::*;

    #[test]
    fn systemd_unit_dir_honours_an_absolute_xdg_config_home_only() {
        let home = Path::new("/h");
        let dir = |xdg: Option<&str>| user_dir_in(home, xdg.map(Into::into));
        assert_eq!(dir(None), Path::new("/h/.config/systemd/user"));
        assert_eq!(dir(Some("/c")), Path::new("/c/systemd/user"));
        assert_eq!(dir(Some("rel")), Path::new("/h/.config/systemd/user"));
        assert_eq!(dir(Some("")), Path::new("/h/.config/systemd/user"));
    }
}
