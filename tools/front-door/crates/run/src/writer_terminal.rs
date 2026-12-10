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

/// Whether settlement proved that the host repository holds the writer's work.
/// The import receipt cannot say this: it is also `Done` for a writer cancelled
/// before its import, or whose worktree was removed.
pub(crate) fn host_holds_work(attempt: &Directory) -> Result<bool> {
    let archive = match crate::artifacts::subdir(attempt, OsStr::new("quarantine"), false) {
        Ok(archive) => archive,
        Err(RunError::Filesystem(error)) if error.is_not_found() => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(raw) = crate::artifacts::read_sealed(&archive, "manifest.json", crate::RECORD_LIMIT)?
    else {
        return Ok(false);
    };
    let manifest: serde_json::Value = crate::db::decode(&raw)?;
    if manifest["disposition"] != WRITER_SETTLED {
        return Ok(false);
    }
    let Ok(scope) =
        serde_json::from_value::<provenant_records::custody::Scope>(manifest["scope"].clone())
    else {
        return Ok(false);
    };
    // The disposition is sealed before settlement ends, so a crash can leave it
    // beside a settlement that still has to read the view.
    if !crate::settlement::is_complete(attempt, scope)? {
        return Ok(false);
    }
    // Staged paths and an unfinished merge are never imported: settlement keeps
    // them in the private view for a person to resume. Only recovery records
    // them, so their absence proves nothing and the index is read below.
    for retained in ["retained-index.json", "private-merge-retained.json"] {
        if crate::artifacts::read_sealed(attempt, retained, crate::RECORD_LIMIT)?.is_some() {
            return Ok(false);
        }
    }
    let Some(head) = terminal_head(attempt)? else {
        return Ok(false);
    };
    // A view that cannot be read proves nothing, so it is kept.
    Ok(crate::objects::view_holds_only(attempt, head).unwrap_or(false))
}
