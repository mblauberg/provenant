//! The proofs that let a writer's scratch `tmp`, which holds its private Git
//! view, be freed (#4218).
//!
//! The invariant: deleting scratch never deletes a Git object the host lacks.
//! The view's own object store is the only place such an object can live, so
//! when the host holds every object of it, the whole `tmp` goes ([`Disposable`]);
//! when it does not, the private Git stays and the rest of `tmp` goes
//! ([`Trimmable`]). Every removal of an attempt's `tmp` takes one of them, and
//! only [`prove`] makes them, so a caller cannot reach a removal without the
//! proof. A proof borrows the locks that exclude settlement and guardians, so it
//! cannot outlive them, and the caller removes under the same locks it proved
//! under.
use crate::*;
use provenant_core::{AttemptId, CancelToken, GitOid};
use provenant_os::fs::{Directory, LockGuard};
use std::{ffi::OsStr, time::Duration};

/// An attempt's record directory with its publication lock and its writer lock
/// (when the attempt has one) held by the caller.
pub(crate) struct Excluded<'a> {
    attempt: &'a Directory,
    _publication: &'a LockGuard,
    _writer: Option<&'a LockGuard>,
}

impl<'a> Excluded<'a> {
    pub(crate) fn new(
        attempt: &'a Directory,
        publication: &'a LockGuard,
        writer: Option<&'a LockGuard>,
    ) -> Self {
        Self {
            attempt,
            _publication: publication,
            _writer: writer,
        }
    }
}

/// What one proof may spend: the caller's cancellation and the time its pass or
/// preview has left. A view gets at most a small ceiling of that, and running
/// out is "unreadable, retry later", never "not held".
pub(crate) struct Budget<'a> {
    pub(crate) cancel: &'a CancelToken,
    pub(crate) remaining: Duration,
}

impl<'a> Budget<'a> {
    pub(crate) fn new(cancel: &'a CancelToken, remaining: Duration) -> Self {
        Self { cancel, remaining }
    }

    /// A caller with no pass budget: only the per-view ceiling and cancellation.
    pub(crate) fn cancellable(cancel: &'a CancelToken) -> Self {
        Self::new(cancel, Duration::MAX)
    }
}

/// Proof that the host holds every object in the attempt's scratch view, so all
/// of `tmp` may go.
pub(crate) struct Disposable<'a> {
    id: AttemptId,
    /// The settled head a view was proved held at, when a view was read.
    head: Option<GitOid>,
    excluded: Option<Excluded<'a>>,
}

impl Disposable<'_> {
    /// The attempt whose scratch this proof covers.
    pub(crate) fn id(&self) -> AttemptId {
        self.id
    }

    /// Seal that a removal proved at this head has begun, under the locks the proof
    /// holds and before the first unlink. A removal that stops part way leaves
    /// a view no proof can read, so a later pass finishes it on this record alone.
    pub(crate) fn begin(&self) -> Result<()> {
        let (Some(head), Some(excluded)) = (self.head, self.excluded.as_ref()) else {
            return Ok(());
        };
        let record = serde_json::json!({"schema_version": 1, "head": head.to_string()});
        crate::artifacts::replace(
            excluded.attempt,
            provenant_records::AttemptFile::ScratchFree.name(),
            &crate::db::bytes(&record)?,
            crate::RECORD_LIMIT,
        )
    }

    /// A proof for a fixture that has no attempt behind it. Production code
    /// cannot call this; a test of a remover's own mechanics can.
    #[cfg(test)]
    pub(crate) fn unchecked_for_fixture(id: AttemptId) -> Disposable<'static> {
        Disposable {
            id,
            head: None,
            excluded: None,
        }
    }
}

/// Proof that the view's own Git holds objects the host lacks: everything in
/// `tmp` goes except the bound candidate's `git-common` and `git-objects`.
pub(crate) struct Trimmable<'a> {
    id: AttemptId,
    candidate: String,
    _excluded: Option<Excluded<'a>>,
}

impl Trimmable<'_> {
    pub(crate) fn id(&self) -> AttemptId {
        self.id
    }

    /// The bound candidate directory, whose private Git stays.
    pub(crate) fn candidate(&self) -> &str {
        &self.candidate
    }

    #[cfg(test)]
    pub(crate) fn unchecked_for_fixture(id: AttemptId, candidate: &str) -> Trimmable<'static> {
        Trimmable {
            id,
            candidate: candidate.into(),
            _excluded: None,
        }
    }
}

/// What a proof lets a caller remove.
pub(crate) enum Removal<'a> {
    Free(Disposable<'a>),
    Trim(Trimmable<'a>),
}

/// Whether the attempt record's `provider_launched` fact may stand in for the
/// view check. A provider that never ran wrote nothing to its view.
#[derive(Clone, Copy)]
pub(crate) enum Provider {
    /// Treat the provider as launched, whatever the record says.
    Unknown,
    /// Trust `provider_launched == Some(false)`.
    Recorded,
}

/// Why a view is kept whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Settlement has not finished with the view. It decides nothing yet, and a
    /// later pass can.
    Pending,
    /// Settlement kept the view for a person, or no proof exists that a later
    /// pass could supply.
    Outstanding(&'static str),
    /// The view could not be read in time, which proves nothing. A later pass
    /// tries again.
    Unreadable(String),
}

impl Keep {
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Pending => "settlement has not finished with the private view".into(),
            Self::Outstanding(reason) => (*reason).into(),
            Self::Unreadable(error) => format!("the private view could not be read: {error}"),
        }
    }
}

pub(crate) enum Verdict<'a> {
    Remove(Removal<'a>),
    Keep(Keep),
}

enum Status {
    /// No view, or nothing in it to prove.
    NoView,
    Keep(Keep),
    /// Settlement ended at this head; the host decides the rest.
    Settled(GitOid),
}

/// What the attempt directory says about its view, without Git or the locks.
fn status(attempt: &Directory, launched: bool) -> Result<Status> {
    // Private Git objects live in the sibling scratch's `tmp` (#3947). A
    // read-only attempt has no binding and nothing to keep, and its linked or
    // loose-mode tmp must stay collectable so GC can report the refusal at its
    // own path instead of aborting the whole census. A launched writer without a
    // binding is not that case: the request decides, and a request that cannot be
    // read keeps the view. A writer that never launched never had a view to bind.
    match attempt.metadata_at(OsStr::new("writer-objects.json"), false) {
        Ok(_) => {}
        Err(error) if error.is_not_found() && !launched => return Ok(Status::NoView),
        Err(error) if error.is_not_found() => {
            return Ok(match crate::writer::sealed_writer(attempt) {
                Ok(None) => Status::NoView,
                Err(error) => Status::Keep(Keep::Unreadable(error.to_string())),
                Ok(Some(_)) => match crate::plan::temporary_exists(attempt) {
                    Ok(false) => Status::NoView,
                    Ok(true) => Status::Keep(Keep::Outstanding(
                        "the writer has no private Git binding, so its private Git is kept",
                    )),
                    Err(error) => Status::Keep(Keep::Unreadable(error.to_string())),
                },
            });
        }
        Err(error) => return Err(error.into()),
    }
    if !crate::plan::temporary_exists(attempt)? {
        return Ok(Status::NoView);
    }
    Ok(match crate::writer::settlement(attempt)? {
        crate::writer::Settlement::Settled(head) => Status::Settled(head),
        crate::writer::Settlement::Pending => Status::Keep(Keep::Pending),
        crate::writer::Settlement::Kept => Status::Keep(Keep::Outstanding(
            "settlement did not import the writer's work, so its private Git is kept for recovery",
        )),
    })
}

/// Why the view is kept whole, if the attempt directory alone says so. Use it
/// to skip work; only [`prove`] authorises a removal.
pub(crate) fn view_status(attempt: &Directory, launched: bool) -> Result<Option<Keep>> {
    Ok(match status(attempt, launched)? {
        Status::Keep(keep) => Some(keep),
        Status::NoView | Status::Settled(_) => None,
    })
}

fn uncertain_loss(record: &AttemptRecord) -> bool {
    matches!(
        record.state,
        AttemptState::Terminal {
            outcome: Outcome::Lost,
            exit_code: None,
            ..
        }
    ) && record.exit_evidence.is_none()
}

/// What the attempt directory and record settle before any Git runs.
enum Pre<'a> {
    /// Nothing in the view to prove.
    Free(Option<Excluded<'a>>),
    Keep(Keep),
    /// Settlement ended at this head; the host decides the rest.
    Settled(Excluded<'a>, GitOid),
}

fn precheck<'a>(
    id: AttemptId,
    excluded: Option<Excluded<'a>>,
    record: Option<&AttemptRecord>,
    provider: Provider,
) -> Result<Pre<'a>> {
    // The proof covers the directory it read, so the id must be that directory's.
    if let Some(excluded) = excluded.as_ref()
        && excluded.attempt.current_path()?.file_name() != Some(OsStr::new(&id.to_string()))
    {
        return Err(RunError::Validation("scratch proof names another attempt"));
    }
    // A sealed marker outranks the record: it is evidence that work was kept.
    if matches!(provider, Provider::Recorded)
        && record.is_some_and(|record| record.provider_launched == Some(false))
        && match excluded.as_ref() {
            Some(excluded) => !crate::writer::retained_marker(excluded.attempt)?,
            None => true,
        }
    {
        return Ok(Pre::Free(excluded));
    }
    if record.is_some_and(uncertain_loss) {
        return Ok(Pre::Keep(Keep::Outstanding(
            "the attempt's loss is not proven, so its private Git is kept",
        )));
    }
    let Some(excluded) = excluded else {
        return Ok(Pre::Keep(Keep::Outstanding(
            "without its attempt directory nothing can show what the host holds, so its private Git is kept",
        )));
    };
    let launched = record.is_none_or(|record| record.provider_launched != Some(false));
    Ok(match status(excluded.attempt, launched)? {
        Status::NoView => Pre::Free(Some(excluded)),
        Status::Keep(keep) => Pre::Keep(keep),
        Status::Settled(head) => Pre::Settled(excluded, head),
    })
}

/// Whether the writer's worktree lies inside its own `tmp`, where unstaged and
/// untracked work would go with it. No launch mode puts it there: a lane's `tmp`
/// is temporary by contract and its work belongs in its worktree or in Git. The
/// view that breaks the contract is kept whole.
fn worktree_in_scratch(attempt: &Directory) -> Result<bool> {
    let Some(writer) = crate::writer::sealed_writer(attempt)? else {
        return Ok(false);
    };
    let tmp = crate::plan::temporary_dir(attempt)?.current_path()?;
    let tmps = [
        std::fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone()),
        tmp,
    ];
    let canonical =
        std::fs::canonicalize(&writer.worktree).unwrap_or_else(|_| writer.worktree.clone());
    Ok(tmps
        .iter()
        .any(|tmp| writer.worktree.starts_with(tmp) || canonical.starts_with(tmp)))
}

/// Whether a removal of this attempt's `tmp` was proved at `head` and begun.
fn released(attempt: &Directory, head: GitOid) -> bool {
    crate::artifacts::read_sealed(
        attempt,
        provenant_records::AttemptFile::ScratchFree.name(),
        crate::RECORD_LIMIT,
    )
    .ok()
    .flatten()
    .and_then(|raw| crate::db::decode::<serde_json::Value>(&raw).ok())
    .is_some_and(|record| record["head"] == head.to_string())
}

/// Whether the attempt's payload must stay whole because its view is kept: the
/// part of the proof that needs no Git, so a payload pass pays nothing for it.
pub(crate) fn pinned(
    id: AttemptId,
    excluded: Excluded<'_>,
    record: &AttemptRecord,
) -> Result<bool> {
    Ok(matches!(
        precheck(id, Some(excluded), Some(record), Provider::Unknown)?,
        Pre::Keep(_)
    ))
}

/// Prove what may be removed from the attempt's scratch. `excluded` is `None`
/// only when the attempt directory is missing, which proves nothing unless the
/// record says the provider never ran.
pub(crate) fn prove<'a>(
    id: AttemptId,
    excluded: Option<Excluded<'a>>,
    record: Option<&AttemptRecord>,
    provider: Provider,
    budget: &Budget<'_>,
) -> Result<Verdict<'a>> {
    let free = |excluded, head| Verdict::Remove(Removal::Free(Disposable { id, head, excluded }));
    let (excluded, head) = match precheck(id, excluded, record, provider)? {
        Pre::Free(excluded) => return Ok(free(excluded, None)),
        Pre::Keep(keep) => return Ok(Verdict::Keep(keep)),
        Pre::Settled(excluded, head) => (excluded, head),
    };
    if worktree_in_scratch(excluded.attempt)? {
        return Ok(Verdict::Keep(Keep::Outstanding(
            "the writer's worktree is inside its scratch, so its unstaged work is kept",
        )));
    }
    // A removal that began at this head and stopped is finished, not read again:
    // the view it was proved on may be half gone. Keeps outrank it (above).
    if released(excluded.attempt, head) {
        return Ok(free(Some(excluded), None));
    }
    let project = match crate::writer::host_checkout(excluded.attempt) {
        Ok(Some(project)) => project,
        Ok(None) => {
            return Ok(Verdict::Keep(Keep::Unreadable(
                "no host checkout is recorded".into(),
            )));
        }
        Err(error) => return Ok(Verdict::Keep(Keep::Unreadable(error.to_string()))),
    };
    Ok(
        match crate::objects::view_holds_only(excluded.attempt, head, &project, budget) {
            Ok(crate::objects::ViewState::Held) => free(Some(excluded), Some(head)),
            Ok(crate::objects::ViewState::Unheld(candidate)) => {
                Verdict::Remove(Removal::Trim(Trimmable {
                    id,
                    candidate,
                    _excluded: Some(excluded),
                }))
            }
            Err(error) => Verdict::Keep(Keep::Unreadable(error.to_string())),
        },
    )
}

/// What a pass holding the locks would do with an attempt's scratch, for tests.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    Free,
    Trim,
    Keep(Keep),
}

/// Prove an attempt's scratch under its own locks, as a removal does, without
/// removing anything. The attempt's record is taken as unknown.
#[cfg(test)]
pub(crate) fn probe(attempt: &Directory, budget: &Budget<'_>, call: &Request<'_>) -> Result<Probe> {
    use provenant_os::fs::LockMode;
    // A settlement or guardian that has just finished may still hold a lock.
    let lock = |name: &str| {
        attempt.lock(
            OsStr::new(name),
            LockMode::Exclusive,
            call.lock_budget(),
            call.cancel,
            call.clock,
        )
    };
    let (publication, writer) = (lock("publication.lock")?, lock("writer.lock")?);
    let id = attempt
        .current_path()?
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| AttemptId::parse(name).ok())
        .ok_or(RunError::Validation("attempt directory name"))?;
    let excluded = Excluded::new(attempt, &publication, Some(&writer));
    Ok(
        match prove(id, Some(excluded), None, Provider::Unknown, budget)? {
            Verdict::Remove(Removal::Free(_)) => Probe::Free,
            Verdict::Remove(Removal::Trim(_)) => Probe::Trim,
            Verdict::Keep(keep) => Probe::Keep(keep),
        },
    )
}
