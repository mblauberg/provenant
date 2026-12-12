use super::{LandingError, model::*};
use provenant_os::fs::{Directory, PublishMode as FsPublishMode};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApprovalCarryReceipt {
    pub repository: String,
    pub number: u64,
    pub approved_head: String,
    pub current_head: String,
    pub base_head: String,
    pub kind: provenant_cli::domains::ApprovalCarry,
    /// The layer and key that declared the format command, when this carry was
    /// a format carry. Named so a reader can tell configured from detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_source: Option<provenant_records::Source>,
    #[serde(default)]
    pub extra: provenant_records::ExtraFields,
}

fn carry_dir(state: &Path) -> PathBuf {
    state.join("landing").join("approval-carry")
}

fn repository_key(repository: &str) -> String {
    Sha256::digest(repository.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn write_approval_carry(
    state: &Path,
    receipt: &ApprovalCarryReceipt,
) -> Result<(), LandingError> {
    let name = format!(
        "{}-{}-{}.json",
        repository_key(&receipt.repository),
        receipt.number,
        component(&receipt.current_head)?
    );
    let bytes =
        serde_json::to_vec_pretty(receipt).map_err(|e| failed("encode approval carry", e))?;
    write_publication(&carry_dir(state).join(name), &bytes)
}

pub fn read_approval_carry(
    state: &Path,
    repository: &str,
    number: u64,
    head: &str,
) -> Result<Option<ApprovalCarryReceipt>, LandingError> {
    let path = carry_dir(state).join(format!(
        "{}-{number}-{}.json",
        repository_key(repository),
        component(head)?
    ));
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed("read approval carry", error)),
    };
    let receipt: ApprovalCarryReceipt =
        provenant_records::decode(file, provenant_records::Limits::default())
            .map_err(|error| failed("decode approval carry", error))?;
    if receipt.repository != repository || receipt.number != number || receipt.current_head != head
    {
        return Err(LandingError::Failed(
            "approval carry identity mismatch".into(),
        ));
    }
    Ok(Some(receipt))
}

#[allow(clippy::print_stderr)]
pub fn read_latest_approval_carry(
    state: &Path,
    repository: &str,
    number: u64,
) -> Result<Option<ApprovalCarryReceipt>, LandingError> {
    let directory = carry_dir(state);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed("list approval carries", error)),
    };
    let prefix = format!("{}-{number}-", repository_key(repository));
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let file = match std::fs::File::open(entry.path()) {
            Ok(file) => file,
            Err(error) => {
                provenant_records::warning::warn(
                    provenant_records::warning::Warning::new(
                        provenant_records::warning::APPROVAL_RECEIPT_UNREADABLE,
                        format!(
                            "failed to open approval carry receipt {}: {error}",
                            entry.path().display()
                        ),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::APPROVAL_RECEIPT_UNREADABLE,
                        ),
                    )
                    .subject(entry.path().display().to_string()),
                );
                continue;
            }
        };
        let receipt: ApprovalCarryReceipt =
            match provenant_records::decode(file, provenant_records::Limits::default()) {
                Ok(receipt) => receipt,
                Err(error) => {
                    provenant_records::warning::warn(
                        provenant_records::warning::Warning::new(
                            provenant_records::warning::APPROVAL_RECEIPT_UNREADABLE,
                            format!(
                                "corrupt approval carry receipt in {}: {error}",
                                entry.path().display()
                            ),
                            provenant_records::warning::detected_source(
                                provenant_records::warning::APPROVAL_RECEIPT_UNREADABLE,
                            ),
                        )
                        .subject(entry.path().display().to_string()),
                    );
                    continue;
                }
            };
        if receipt.repository == repository && receipt.number == number {
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((modified, receipt));
        }
    }
    Ok(candidates
        .into_iter()
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, receipt)| receipt))
}

fn failed(context: &str, error: impl std::fmt::Display) -> LandingError {
    LandingError::Failed(format!("{context}: {error}"))
}

/// File-name component for a commit or target; refuses anything that could escape its directory.
fn component(value: &str) -> Result<String, LandingError> {
    if value.is_empty() {
        return Err(LandingError::Failed("empty receipt key".into()));
    }
    Ok(value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect())
}

fn pending_dir(state: &Path) -> PathBuf {
    state.join("landing").join("pending")
}

/// Serialize pending-state recovery and publication across local land processes.
pub fn lock(state: &Path) -> Result<provenant_os::fs::LockGuard, LandingError> {
    let directory = state.join("landing");
    std::fs::create_dir_all(&directory).map_err(|e| failed("create landing state directory", e))?;
    let directory = provenant_os::fs::Directory::open_anchor(&directory)
        .map_err(|e| failed("open landing state directory", e))?;
    directory
        .try_lock(
            "publication.lock".as_ref(),
            provenant_os::fs::LockMode::Exclusive,
        )
        .map_err(|e| match e {
            provenant_os::fs::FsError::LockTimeout { .. } => LandingError::Busy,
            e => failed("acquire landing publication lock", e),
        })
}

fn receipt_dir(state: &Path) -> PathBuf {
    state.join("landing").join("receipts")
}

/// Publish `bytes` at `path` through the directory-owned staged writer.
pub(in crate::pr) fn write_publication(path: &Path, bytes: &[u8]) -> Result<(), LandingError> {
    let parent = path
        .parent()
        .ok_or_else(|| LandingError::Failed("receipt path has no parent".into()))?;
    std::fs::create_dir_all(parent).map_err(|e| failed("create state directory", e))?;
    let directory =
        Directory::open_anchor(parent).map_err(|e| failed("open state directory", e))?;
    let name = path
        .file_name()
        .ok_or_else(|| LandingError::Failed("receipt path has no file name".into()))?;
    directory
        .atomic_write(name, ".stage-", bytes, FsPublishMode::Replace)
        .and_then(|publication| publication.require_durable())
        .map_err(|error| failed("publish record", error))
}

/// Persist a receipt, including approved-to-landed mappings and shadow decisions.
///
/// `path` is the project state directory; the receipt lands under it, keyed by candidate
/// commit and shadow flag, so a shadow run never overwrites a real receipt.
pub fn write_receipt(path: &Path, receipt: &LandingReceipt) -> Result<(), LandingError> {
    let path = receipt_path(path, &receipt.candidate, receipt.shadow)?;
    let bytes = serde_json::to_vec_pretty(receipt).map_err(|e| failed("encode receipt", e))?;
    write_publication(&path, &bytes)
}

/// Resolve the contained path for a candidate receipt without exposing its filename format.
pub fn receipt_path(state: &Path, commit: &str, shadow: bool) -> Result<PathBuf, LandingError> {
    let kind = if shadow { "shadow" } else { "landed" };
    Ok(receipt_dir(state).join(format!("{}.{kind}.json", component(commit)?)))
}

/// Read a receipt through the bounded record decoder, preserving fields from newer minor
/// releases when the receipt is written again.
#[cfg(test)]
pub fn read_receipt(
    state: &Path,
    commit: &str,
    shadow: bool,
) -> Result<Option<LandingReceipt>, LandingError> {
    let path = receipt_path(state, commit, shadow)?;
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed("read receipt", error)),
    };
    let receipt: LandingReceipt =
        provenant_records::decode(file, provenant_records::Limits::default())
            .map_err(|error| failed("decode receipt", error))?;
    if receipt.candidate != commit || receipt.shadow != shadow {
        return Err(LandingError::Failed("receipt identity mismatch".into()));
    }
    Ok(Some(receipt))
}

/// Record the overall run, including selections that never produced a candidate.
#[allow(clippy::disallowed_methods, reason = "unique receipt name")]
pub fn write_run_summary(
    state: &Path,
    report: &super::driver::Report,
    shadow: bool,
) -> Result<(), LandingError> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| failed("receipt clock", e))?
        .as_nanos();
    let name = format!(
        "run-{nanos:x}-{:x}-{:x}.json",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let value = serde_json::json!({"shadow": shadow, "outcomes": report.outcomes, "receipts": report.receipts, "warnings": report.warnings, "local_follow_up": report.local_steps});
    let bytes = serde_json::to_vec_pretty(&value).map_err(|e| failed("encode run summary", e))?;
    write_publication(&receipt_dir(state).join(name), &bytes)
}

pub fn pending_path(
    state: &Path,
    repository: &str,
    candidate: &Candidate,
) -> Result<PathBuf, LandingError> {
    Ok(pending_dir(state).join(format!(
        "{}-{}.json",
        component(repository)?,
        component(&candidate.commit)?
    )))
}

#[cfg(test)]
thread_local! { pub(super) static FAIL_SETTLE_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

/// Persist the candidate and policy evidence before a publication can become uncertain.
pub fn record_pending(state: &Path, attempt: &PendingAttempt) -> Result<(), LandingError> {
    #[cfg(test)]
    if attempt.settled.is_some() && FAIL_SETTLE_WRITE.with(|flag| flag.replace(false)) {
        return Err(LandingError::Failed(
            "injected marker rewrite failure".into(),
        ));
    }
    let bytes = serde_json::to_vec_pretty(attempt).map_err(|e| failed("encode pending", e))?;
    write_publication(
        &pending_path(state, &attempt.repository, &attempt.candidate)?,
        &bytes,
    )
}

/// Read pending publication attempts for a target before any retry or cleanup.
pub fn pending(
    state: &Path,
    repository: &str,
    target: &str,
) -> Result<Vec<PendingAttempt>, LandingError> {
    let entries = match std::fs::read_dir(pending_dir(state)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed("read pending directory", error)),
    };
    let mut found = Vec::new();
    let prefix = format!("{}-", component(repository)?);
    for entry in entries {
        let path = entry.map_err(|e| failed("read pending entry", e))?.path();
        if path.extension().is_none_or(|ext| ext != "json")
            || !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|e| failed("read pending record", e))?;
        // A record that cannot be read is a durable-state problem: refuse rather than skip,
        // because skipping could hide an uncertain publication.
        let attempt: PendingAttempt =
            provenant_records::decode(bytes.as_slice(), provenant_records::Limits::default())
                .map_err(|e| failed(&format!("decode {}", path.display()), e))?;
        if attempt.repository == repository && attempt.target == target {
            found.push(attempt);
        }
    }
    found.sort_by(|a, b| a.candidate.commit.cmp(&b.candidate.commit));
    Ok(found)
}

/// Layer names only the landing policy before the shared vocabulary wrote.
const LEGACY_ONLY_LAYERS: [&str; 4] = ["bundled", "repository", "target_rule", "invocation"];

/// The nested-source layers a pending record carries, in both policy copies.
fn nested_layers(value: &serde_json::Value) -> Vec<&str> {
    ["/policy", "/settled/record/policy"]
        .into_iter()
        .filter_map(|pointer| value.pointer(pointer))
        .flat_map(|policy| {
            ["fields", "budget_rate_micros_per_minute"]
                .into_iter()
                .filter_map(|map| policy.get(map).and_then(serde_json::Value::as_object))
                .flat_map(|fields| fields.values())
        })
        .filter_map(|field| {
            field
                .pointer("/source/layer")
                .and_then(serde_json::Value::as_str)
        })
        .collect()
}

/// Map a layer name from the landing policy's own vocabulary (before 2.9) onto
/// the shared one. That vocabulary called the repository's files `repository`
/// and host state for one project `project`, so `project` is ambiguous on its
/// own: a record is read as legacy when any of its layers is a legacy-only
/// name. The old resolver wrote `bundled` for every landing setting the host
/// did not set, so only a record with every setting configured lacks a marker;
/// it is then read in the shared vocabulary, and the only cost is that a
/// `project` label reads as the repository layer, since landing decisions
/// test only for `host` and `default`. Every other spelling is kept for
/// validation to judge.
fn retired_layer(layer: serde_json::Value, legacy: bool) -> serde_json::Value {
    if !legacy {
        return layer;
    }
    match layer.as_str() {
        Some("bundled") => "default".into(),
        Some("repository") => "project".into(),
        Some("project") => "host_project".into(),
        Some("target_rule") => "route".into(),
        Some("invocation") => "launch".into(),
        _ => layer,
    }
}

/// Convert the old nested policy provenance while holding the publication lock.
/// Validate the complete record before publishing it so interrupted landings
/// are never replaced by a record the production reader cannot resume.
fn rewrite_pending(bytes: &[u8]) -> Result<Option<Vec<u8>>, LandingError> {
    let mut value: serde_json::Value =
        provenant_records::decode(bytes, provenant_records::Limits::default())
            .map_err(|error| failed("decode pending record", error))?;
    let legacy = nested_layers(&value)
        .iter()
        .any(|layer| LEGACY_ONLY_LAYERS.contains(layer));
    let mut rewritten = false;
    for pointer in ["/policy", "/settled/record/policy"] {
        let Some(policy) = value.pointer_mut(pointer) else {
            continue;
        };
        for map in ["fields", "budget_rate_micros_per_minute"] {
            let Some(fields) = policy
                .get_mut(map)
                .and_then(serde_json::Value::as_object_mut)
            else {
                continue;
            };
            for field in fields.values_mut() {
                let Some(object) = field.as_object_mut() else {
                    continue;
                };
                if object.contains_key("layer") {
                    continue;
                }
                let Some(source) = object.remove("source") else {
                    continue;
                };
                let source = source
                    .as_object()
                    .ok_or_else(|| LandingError::Failed("invalid pending policy source".into()))?;
                let layer = source
                    .get("layer")
                    .cloned()
                    .ok_or_else(|| LandingError::Failed("missing pending policy layer".into()))?;
                let key = source
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| LandingError::Failed("missing pending policy key".into()))?;
                let origin = match source.get("path").filter(|path| !path.is_null()) {
                    Some(path) => format!(
                        "{}#{key}",
                        path.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| path.to_string())
                    ),
                    None => key.to_owned(),
                };
                object.insert("layer".into(), retired_layer(layer, legacy));
                object.insert("origin".into(), origin.into());
                rewritten = true;
            }
        }
    }
    let _: PendingAttempt = serde_json::from_value(value.clone())
        .map_err(|error| failed("validate pending record", error))?;
    if rewritten {
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|error| failed("encode pending record", error))?;
        Ok(Some(bytes))
    } else {
        Ok(None)
    }
}

pub(crate) fn preflight_pending(state: &Path) -> Result<(), LandingError> {
    let path = pending_dir(state);
    let entries = match std::fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed("read pending directory", error)),
    };
    let landing = path
        .parent()
        .ok_or_else(|| failed("locate landing state directory", "missing parent"))?;
    let landing_directory = Directory::open_anchor(landing)
        .map_err(|error| failed("open landing state directory", error))?;
    landing_directory
        .probe_lock_openable(OsStr::new("publication.lock"))
        .map_err(|error| failed("open landing publication lock", error))?;
    landing_directory
        .probe_writable()
        .map_err(|error| failed("probe landing state directory", error))?;
    for entry in entries {
        let path = entry
            .map_err(|error| failed("read pending entry", error))?
            .path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|error| failed("read pending record", error))?;
        if rewrite_pending(&bytes)?.is_some() {
            let parent = path
                .parent()
                .ok_or_else(|| failed("locate pending record directory", "missing parent"))?;
            Directory::open_anchor(parent)
                .and_then(|directory| directory.probe_writable())
                .map_err(|error| failed("probe pending record directory", error))?;
        }
    }
    Ok(())
}

pub(crate) fn migrate_pending(state: &Path) -> Result<Vec<String>, LandingError> {
    let path = pending_dir(state);
    let entries = match std::fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed("read pending directory", error)),
    };
    let _lock = lock(state)?;
    let mut changed = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| failed("read pending entry", error))?
            .path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|error| failed("read pending record", error))?;
        if let Some(bytes) = rewrite_pending(&bytes)? {
            write_publication(&path, &bytes)?;
            changed.push(path.display().to_string());
        }
    }
    Ok(changed)
}

/// Remove the durable pending marker only after its receipt is settled.
pub fn clear_pending(
    state: &Path,
    repository: &str,
    candidate: &Candidate,
) -> Result<(), LandingError> {
    let path = pending_path(state, repository, candidate)?;
    match std::fs::remove_file(&path) {
        Ok(()) => {
            let dir = std::fs::File::open(pending_dir(state))
                .map_err(|e| failed("open pending directory", e))?;
            dir.sync_all()
                .map_err(|e| failed("sync pending directory", e))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed("clear pending record", error)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pr::landing::test_support::LandingFixture;
    #[allow(
        unused_imports,
        reason = "used only by #[test] functions, which the worktrees driver compiles out"
    )]
    use std::collections::BTreeMap;

    #[test]
    fn pending_migration_preflight_refuses_a_nonregular_publication_lock() {
        let root = tempfile::tempdir().unwrap();
        let landing = root.path().join("landing");
        std::fs::create_dir_all(landing.join("pending")).unwrap();
        std::fs::write(landing.join("pending").join("pending.json"), b"record").unwrap();
        std::fs::create_dir(landing.join("publication.lock")).unwrap();

        let result = preflight_pending(root.path());

        assert!(result.is_err(), "nonregular landing lock passed preflight");
        assert!(landing.join("pending/pending.json").exists());
        assert!(landing.join("publication.lock").is_dir());
    }

    pub(crate) fn candidate(commit: &str) -> Candidate {
        LandingFixture::candidate(commit)
    }
    pub(crate) fn policy() -> crate::pr::landing::policy::LandPolicy {
        LandingFixture::policy()
    }
    pub(crate) fn definition() -> GateDefinition {
        LandingFixture::definition()
    }
    pub(crate) fn evidence(commit: &str) -> GateEvidence {
        LandingFixture::evidence(commit, GateResult::Passed, None)
    }
    pub(crate) fn receipt(commit: &str, shadow: bool) -> LandingReceipt {
        LandingFixture::receipt(commit, shadow)
    }
    pub(crate) fn attempt(target: &str, commit: &str) -> PendingAttempt {
        PendingAttempt {
            repository: "fake-repository".into(),
            target: target.into(),
            candidate: candidate(commit),
            policy: policy(),
            gate_definition: definition(),
            gate_evidence: evidence(commit),
            publish: PublishDecision {
                mode: PublishMode::RestOrdered,
                reason: "test".into(),
                extra: Default::default(),
            },
            cost: CostEstimate::Known {
                micros: 1,
                extra: Default::default(),
            },
            settled: None,
            dispatched: None,
            started_at: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn publication_lock_excludes_other_landings_until_released() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let held = lock(dir.path())?;
        assert!(lock(dir.path()).is_err());
        drop(held);
        let _next = lock(dir.path())?;
        Ok(())
    }

    #[test]
    fn pending_survives_reload_and_is_scoped_to_target() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        assert!(pending(dir.path(), "fake-repository", "main")?.is_empty());
        record_pending(dir.path(), &attempt("main", "c1"))?;
        record_pending(dir.path(), &attempt("other", "c2"))?;
        let mut other_repository = attempt("main", "c1");
        other_repository.repository = "another-repository".into();
        record_pending(dir.path(), &other_repository)?;
        assert_eq!(
            pending(dir.path(), "another-repository", "main")?,
            vec![other_repository]
        );
        let found = pending(dir.path(), "fake-repository", "main")?;
        assert_eq!(found, vec![attempt("main", "c1")]);
        clear_pending(dir.path(), "fake-repository", &candidate("c1"))?;
        clear_pending(dir.path(), "fake-repository", &candidate("c1"))?;
        assert!(pending(dir.path(), "fake-repository", "main")?.is_empty());
        assert_eq!(pending(dir.path(), "fake-repository", "other")?.len(), 1);
        Ok(())
    }

    #[test]
    fn old_pending_policy_is_migrated_before_production_read() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let attempt = attempt("main", "c1");
        let path = pending_path(dir.path(), &attempt.repository, &attempt.candidate)?;
        let mut value = serde_json::to_value(&attempt).map_err(|e| failed("encode", e))?;
        value["policy"]["fields"]["legacy"] = serde_json::json!({
            "value": true, "source": {"layer": "host", "path": "/host/config.toml", "key": "domains.pr.land.legacy", "rule": null}
        });
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| failed("mkdir", e))?;
        std::fs::write(&path, serde_json::to_vec(&value).unwrap())
            .map_err(|e| failed("write", e))?;
        assert!(pending(dir.path(), "fake-repository", "main").is_err());
        assert_eq!(migrate_pending(dir.path())?.len(), 1);
        let loaded = pending(dir.path(), "fake-repository", "main")?;
        let source = &loaded[0].policy.fields["legacy"].source;
        assert_eq!(source.layer, provenant_records::Layer::Host);
        assert_eq!(
            source.origin.as_deref(),
            Some("/host/config.toml#domains.pr.land.legacy")
        );
        assert!(migrate_pending(dir.path())?.is_empty());
        Ok(())
    }

    /// Write one pending record whose policy fields carry the nested source
    /// shape with the given layer names, migrate it and return the result.
    fn migrate_layers(
        dir: &Path,
        layers: &[(&str, &str)],
    ) -> Result<Vec<PendingAttempt>, LandingError> {
        let attempt = attempt("main", "c1");
        let path = pending_path(dir, &attempt.repository, &attempt.candidate)?;
        let mut value = serde_json::to_value(&attempt).map_err(|e| failed("encode", e))?;
        for (field, layer) in layers {
            value["policy"]["fields"][field] = serde_json::json!({
                "value": 1, "source": {"layer": layer, "path": null, "key": format!("domains.pr.land.{field}"), "rule": null}
            });
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| failed("mkdir", e))?;
        std::fs::write(&path, serde_json::to_vec(&value).unwrap())
            .map_err(|e| failed("write", e))?;
        migrate_pending(dir)?;
        pending(dir, "fake-repository", "main")
    }

    /// Before 2.9 the landing policy had its own layer names, and `project`
    /// then meant host state for one project. A record using that vocabulary
    /// maps every name onto the shared layer of the same meaning.
    #[test]
    fn legacy_pending_policy_layers_keep_their_meaning() -> Result<(), LandingError> {
        use provenant_records::Layer;
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let cases = [
            ("bundled", Layer::Default),
            ("host", Layer::Host),
            ("repository", Layer::Project),
            ("project", Layer::HostProject),
            ("tier", Layer::Tier),
            ("target_rule", Layer::Route),
            ("invocation", Layer::Launch),
        ];
        let layers: Vec<_> = cases.iter().map(|(name, _)| (*name, *name)).collect();
        let loaded = migrate_layers(dir.path(), &layers)?;
        for (name, layer) in cases {
            assert_eq!(loaded[0].policy.fields[name].source.layer, layer, "{name}");
        }
        Ok(())
    }

    /// A nested record already in the shared vocabulary keeps `project` as
    /// the repository layer, and an unknown name still fails validation.
    #[test]
    fn shared_vocabulary_pending_layers_pass_through_and_unknown_refuse() -> Result<(), LandingError>
    {
        use provenant_records::Layer;
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let loaded = migrate_layers(dir.path(), &[("a", "project"), ("b", "host_project")])?;
        assert_eq!(loaded[0].policy.fields["a"].source.layer, Layer::Project);
        assert_eq!(
            loaded[0].policy.fields["b"].source.layer,
            Layer::HostProject
        );
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        assert!(migrate_layers(dir.path(), &[("a", "bundled"), ("b", "galaxy")]).is_err());
        Ok(())
    }

    #[test]
    fn corrupt_pending_record_refuses_instead_of_hiding_an_attempt() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let attempt = attempt("main", "c1");
        let path = pending_path(dir.path(), &attempt.repository, &attempt.candidate)?;
        record_pending(dir.path(), &attempt)?;
        std::fs::write(path, b"{").map_err(|e| failed("write", e))?;
        assert!(pending(dir.path(), "fake-repository", "main").is_err());
        Ok(())
    }

    #[test]
    fn receipt_round_trips_with_shadow_flag_and_mapping() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let real = receipt("c1", false);
        let shadow = receipt("c1", true);
        write_receipt(dir.path(), &real)?;
        write_receipt(dir.path(), &shadow)?;
        assert_eq!(read_receipt(dir.path(), "c1", false)?, Some(real));
        let shadow_back = read_receipt(dir.path(), "c1", true)?.expect("shadow receipt exists");
        assert!(shadow_back.shadow);
        assert_eq!(shadow_back.approved_to_landed["head"], "landed");
        assert!(read_receipt(dir.path(), "missing", false)?.is_none());
        Ok(())
    }

    #[test]
    fn receipt_keys_are_sanitised_and_empty_keys_refused() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let hostile = receipt("../../evil", false);
        let path = receipt_path(dir.path(), &hostile.candidate, hostile.shadow)?;
        assert!(path.starts_with(dir.path()));
        write_receipt(dir.path(), &hostile)?;
        assert_eq!(
            read_receipt(dir.path(), "../../evil", false)?,
            Some(hostile)
        );
        assert!(write_receipt(dir.path(), &receipt("", false)).is_err());
        Ok(())
    }

    fn round_trip_with_future_field<T>(record: &T) -> Result<(), Box<dyn std::error::Error>>
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let mut payload = serde_json::to_value(record)?;
        payload
            .as_object_mut()
            .expect("stored records are JSON objects")
            .insert(
                "future-from-newer-minor".into(),
                serde_json::json!({"enabled": true}),
            );
        let bytes = serde_json::to_vec(&payload)?;
        let decoded: T =
            provenant_records::decode(bytes.as_slice(), provenant_records::Limits::default())?;
        assert_eq!(serde_json::to_value(decoded)?, payload);
        Ok(())
    }

    fn bounded_round_trip<T>(record: &T) -> Result<(), Box<dyn std::error::Error>>
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let bytes = serde_json::to_vec(record)?;
        let decoded: T =
            provenant_records::decode(bytes.as_slice(), provenant_records::Limits::default())?;
        assert_eq!(&decoded, record);
        Ok(())
    }

    // These enums live in other crates, so the local test table cannot be
    // generated beside their declarations. Exhaustive identity matches make
    // adding a variant a compile-time prompt to extend each case table.
    fn every_gate_kind(
        value: provenant_records::landing::GateKind,
    ) -> provenant_records::landing::GateKind {
        match value {
            provenant_records::landing::GateKind::Checks
            | provenant_records::landing::GateKind::Commands => value,
        }
    }

    fn gate_kinds() -> Vec<provenant_records::landing::GateKind> {
        [
            provenant_records::landing::GateKind::Checks,
            provenant_records::landing::GateKind::Commands,
        ]
        .into_iter()
        .map(every_gate_kind)
        .collect()
    }

    fn every_gate_result(value: GateResult) -> GateResult {
        match value {
            GateResult::Passed
            | GateResult::Failed
            | GateResult::Pending
            | GateResult::Missing
            | GateResult::Skipped
            | GateResult::Neutral => value,
        }
    }

    fn gate_results() -> Vec<GateResult> {
        [
            GateResult::Passed,
            GateResult::Failed,
            GateResult::Pending,
            GateResult::Missing,
            GateResult::Skipped,
            GateResult::Neutral,
        ]
        .into_iter()
        .map(every_gate_result)
        .collect()
    }

    fn every_approval_source(
        value: provenant_cli::domains::ApprovalSource,
    ) -> provenant_cli::domains::ApprovalSource {
        match value {
            provenant_cli::domains::ApprovalSource::ProvenantReview
            | provenant_cli::domains::ApprovalSource::Forge => value,
        }
    }

    fn approval_sources() -> Vec<provenant_cli::domains::ApprovalSource> {
        [
            provenant_cli::domains::ApprovalSource::ProvenantReview,
            provenant_cli::domains::ApprovalSource::Forge,
        ]
        .into_iter()
        .map(every_approval_source)
        .collect()
    }

    fn add_future_field(value: &mut serde_json::Value, field: &str) {
        value
            .as_object_mut()
            .expect("stored values are JSON objects")
            .insert(field.into(), serde_json::json!({"from": "newer minor"}));
    }

    #[test]
    // Spec: docs/specs/state.md#strict-bounded-records
    fn stored_shapes_preserve_newer_fields_through_the_bounded_decoder()
    -> Result<(), Box<dyn std::error::Error>> {
        round_trip_with_future_field(&receipt("c1", false))?;
        round_trip_with_future_field(&attempt("main", "c1"))?;
        for mode in PublishMode::all() {
            bounded_round_trip(&mode)?;
        }
        for outcome in Outcome::all() {
            bounded_round_trip(&outcome)?;
        }
        for estimate in CostEstimate::all() {
            round_trip_with_future_field(&estimate)?;
        }
        for outcome in SettledOutcome::all() {
            round_trip_with_future_field(&outcome)?;
        }
        for kind in gate_kinds() {
            bounded_round_trip(&kind)?;
        }
        for result in gate_results() {
            bounded_round_trip(&result)?;
        }
        for source in approval_sources() {
            bounded_round_trip(&source)?;
        }

        let mut attempt = attempt("main", "candidate");
        attempt.candidate = crate::pr::landing::test_support::LandingFixture::ordered_candidate();
        let pr = &mut attempt.candidate.steps[0].pr;
        pr.approval_evidence = vec![super::super::model::ApprovalEvidence {
            source: provenant_cli::domains::ApprovalSource::Forge,
            reference: "review".into(),
            reviewer: "reviewer".into(),
            head: pr.head.clone(),
            extra: Default::default(),
        }];
        pr.accepted = Some(super::super::model::Accepted {
            reason: "accepted for test fixture".into(),
            actor: "chair".into(),
            extra: Default::default(),
        });
        let policy = LandingFixture::policy();
        attempt.policy = policy;
        let mut record = LandingFixture::receipt(&attempt.candidate.commit, false);
        record.candidate_steps = attempt.candidate.steps.clone();
        record.pull_requests = attempt
            .candidate
            .steps
            .iter()
            .map(|step| step.pr.clone())
            .collect();
        record.outcomes = BTreeMap::from([(2, Outcome::Landed)]);
        record.alarms = vec![super::super::model::Alarm {
            code: "POST_CHECK".into(),
            message: "fixture alarm".into(),
            extra: Default::default(),
        }];
        record.approved_to_landed = BTreeMap::from([("head-2".into(), "landed-2".into())]);
        attempt.settled = Some(super::super::model::SettledAttempt {
            record,
            outcomes: BTreeMap::from([(
                2,
                super::super::model::SettledOutcome::Landed {
                    commit: "landed-2".into(),
                    extra: Default::default(),
                },
            )]),
            landed_commit: Some("landed-2".into()),
            refusal: None,
            receipt_pending: true,
            tree_pending: false,
            follow_pending: false,
            local_follow_pending: false,
            cleanup_pending: true,
            extra: Default::default(),
        });
        let mut payload = serde_json::to_value(&attempt)?;
        add_future_field(&mut payload, "future-attempt-field");
        add_future_field(&mut payload["candidate"], "future-candidate-field");
        add_future_field(&mut payload["candidate"]["steps"][0], "future-step-field");
        add_future_field(
            &mut payload["candidate"]["steps"][0]["pr"],
            "future-pr-field",
        );
        add_future_field(
            &mut payload["candidate"]["steps"][0]["pr"]["accepted"],
            "future-acceptance-field",
        );
        add_future_field(
            &mut payload["candidate"]["steps"][0]["pr"]["approval_evidence"][0],
            "future-approval-field",
        );
        // Closed gate and port declarations discard unknown fields; only the
        // records with explicit extension maps promise to preserve them.
        add_future_field(&mut payload["gate_evidence"], "future-evidence-field");
        add_future_field(&mut payload["policy"], "future-policy-field");
        let policy_fields = payload["policy"]["fields"]
            .as_object_mut()
            .expect("policy fields are a map");
        // Sourced fields now use the closed shared provenance record; the
        // field map and the policy's extension map are the extensible shapes.
        policy_fields.insert(
            "future-sourced-field".into(),
            serde_json::json!({"value": {"from": "newer minor"}, "layer": "default", "origin": "future.toml#future"}),
        );
        add_future_field(&mut payload["policy"], "future-source-field");
        add_future_field(&mut payload["publish"], "future-publish-field");
        add_future_field(&mut payload["cost"], "future-cost-field");
        add_future_field(&mut payload["settled"], "future-settlement-field");
        add_future_field(
            &mut payload["settled"]["record"],
            "future-settled-receipt-field",
        );
        add_future_field(
            &mut payload["settled"]["record"]["candidate_steps"][0],
            "future-settled-step-field",
        );
        add_future_field(
            &mut payload["settled"]["record"]["pull_requests"][0],
            "future-settled-pr-field",
        );
        add_future_field(
            &mut payload["settled"]["record"]["alarms"][0],
            "future-alarm-field",
        );
        add_future_field(
            &mut payload["settled"]["outcomes"]["2"],
            "future-settled-outcome-field",
        );
        add_future_field(
            &mut payload["policy"]["fields"]["future-sourced-field"]["value"],
            "future-target-rule-field",
        );
        let bytes = serde_json::to_vec(&payload)?;
        let decoded: PendingAttempt =
            provenant_records::decode(bytes.as_slice(), provenant_records::Limits::default())?;
        assert_eq!(serde_json::to_value(decoded)?, payload);
        Ok(())
    }

    #[test]
    fn corrupt_approval_carry_receipt_is_warned_and_skipped() -> Result<(), LandingError> {
        let dir = tempfile::tempdir().map_err(|e| failed("tmp", e))?;
        let valid = ApprovalCarryReceipt {
            repository: "org/repo".into(),
            number: 42,
            approved_head: "aaaa".into(),
            current_head: "bbbb".into(),
            base_head: "cccc".into(),
            kind: provenant_cli::domains::ApprovalCarry::CleanMerge,
            format_source: None,
            extra: Default::default(),
        };
        write_approval_carry(dir.path(), &valid)?;
        let corrupt_path =
            carry_dir(dir.path()).join(format!("{}-42-corrupt.json", repository_key("org/repo")));
        std::fs::write(&corrupt_path, b"not valid json")
            .map_err(|e| failed("write corrupt receipt", e))?;
        let read = read_latest_approval_carry(dir.path(), "org/repo", 42)?;
        assert_eq!(read, Some(valid));
        Ok(())
    }
}
