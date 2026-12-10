//! The sealed writer terminal record: the head and push evidence written once
//! when writer custody closes, and its readers.
use crate::{Result, RunError};
use provenant_core::GitOid;
use provenant_os::fs::Directory;
use std::ffi::OsStr;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct WriterTerminal {
    pub schema_version: u64,
    pub head: GitOid,
    /// The remote-tracking tip of the bound branch when custody closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_head: Option<GitOid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_work: Option<provenant_records::run::StopWorkSummary>,
    /// Settlement warnings recorded once, so a resume does not re-emit them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The sealed writer terminal record, if custody has closed.
fn read_terminal(attempt: &Directory) -> Result<Option<WriterTerminal>> {
    let Some(raw) =
        crate::artifacts::read_sealed(attempt, "writer-terminal.json", crate::RECORD_LIMIT)?
    else {
        return Ok(None);
    };
    let terminal: WriterTerminal = crate::db::decode(&raw)?;
    if terminal.schema_version != 1 {
        return Err(RunError::Validation("writer terminal version mismatch"));
    }
    Ok(Some(terminal))
}

/// The terminal Git head, read from the sealed writer terminal record.
pub(crate) fn terminal_head(attempt: &Directory) -> Result<Option<GitOid>> {
    Ok(read_terminal(attempt)?.map(|terminal| terminal.head))
}

/// The remote-tracking tip of the bound branch at the cut, read from the
/// sealed writer terminal record. Diagnostic evidence only: the classifier
/// never reads it, so a push can never change a settlement fact.
pub(crate) fn pushed_head(attempt: &Directory) -> Result<Option<GitOid>> {
    Ok(read_terminal(attempt)?.and_then(|terminal| terminal.pushed_head))
}

/// Sealed only once the host branch contains the lane's verified head.
pub(crate) const WRITER_SETTLED: &str = "writer_settled";

/// Whether settlement sealed that it kept work in the private view for a person.
pub(crate) fn retained_marker(attempt: &Directory) -> Result<bool> {
    for retained in ["retained-index.json", "private-merge-retained.json"] {
        if crate::artifacts::read_sealed(attempt, retained, crate::RECORD_LIMIT)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a writer's private view holds beyond the work settlement published.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HostWork {
    /// Settlement proved the host repository holds everything in the view.
    Held,
    /// Settlement has not finished with the view, so it decides nothing yet.
    /// A later pass can.
    Pending,
    /// The view holds work the host does not, or settlement kept it for a
    /// person. No later pass changes that.
    Outstanding,
    /// The view could not be read, which proves nothing.
    Unreadable(String),
}

/// The writer the sealed request names, `None` for an attempt that has none
/// (a read-only run). A request that cannot be read is an error, never "no writer".
pub(crate) fn sealed_writer(attempt: &Directory) -> Result<Option<crate::WriterRequest>> {
    let raw = crate::artifacts::read_sealed(attempt, "request.json", crate::RECORD_LIMIT)?
        .ok_or(RunError::Validation("the sealed request is missing"))?;
    Ok(crate::db::decode::<crate::CanonicalRequest>(&raw)?
        .task
        .writer)
}

/// The host checkout whose object store answers for the view: the primary
/// checkout the host sealed at launch, else the sealed request's project. The
/// request's project can be the lane's own worktree, which is pruned once its
/// work has merged, so it is only the fallback.
fn host_checkout(attempt: &Directory) -> Result<Option<std::path::PathBuf>> {
    if let Some(raw) =
        crate::artifacts::read_sealed(attempt, super::PRIMARY_PIN, crate::RECORD_LIMIT)?
    {
        let pin: super::PrimaryPin = crate::db::decode(&raw)?;
        return Ok(Some(pin.checkout.into()));
    }
    Ok(sealed_writer(attempt)?.map(|writer| writer.project))
}

/// Whether settlement proved that the host repository holds the writer's work.
/// The import receipt cannot say this: it is also `Done` for a writer cancelled
/// before its import, or whose worktree was removed.
pub(crate) fn host_work(attempt: &Directory) -> Result<HostWork> {
    let archive = match crate::artifacts::subdir(attempt, OsStr::new("quarantine"), false) {
        Ok(archive) => archive,
        Err(RunError::Filesystem(error)) if error.is_not_found() => return Ok(HostWork::Pending),
        Err(error) => return Err(error),
    };
    let Some(raw) = crate::artifacts::read_sealed(&archive, "manifest.json", crate::RECORD_LIMIT)?
    else {
        return Ok(HostWork::Pending);
    };
    let manifest: serde_json::Value = crate::db::decode(&raw)?;
    if manifest["disposition"] != WRITER_SETTLED {
        return Ok(HostWork::Outstanding);
    }
    let Ok(scope) =
        serde_json::from_value::<provenant_records::custody::Scope>(manifest["scope"].clone())
    else {
        return Ok(HostWork::Outstanding);
    };
    // The disposition is sealed before settlement ends, so a crash can leave it
    // beside a settlement that still has to read the view.
    if !crate::settlement::is_complete(attempt, scope)? {
        return Ok(HostWork::Pending);
    }
    // Staged paths and an unfinished merge are never imported: settlement keeps
    // them in the private view for a person to resume. Only recovery records
    // them, so their absence proves nothing and the index is read below.
    if retained_marker(attempt)? {
        return Ok(HostWork::Outstanding);
    }
    let Some(head) = terminal_head(attempt)? else {
        return Ok(HostWork::Pending);
    };
    // A view that cannot be read proves nothing, so it is kept.
    let project = match host_checkout(attempt) {
        Ok(Some(project)) => project,
        Ok(None) => return Ok(HostWork::Unreadable("no host checkout is recorded".into())),
        Err(error) => return Ok(HostWork::Unreadable(error.to_string())),
    };
    Ok(
        match crate::objects::view_holds_only(attempt, head, &project) {
            Ok(true) => HostWork::Held,
            Ok(false) => HostWork::Outstanding,
            Err(error) => HostWork::Unreadable(error.to_string()),
        },
    )
}
