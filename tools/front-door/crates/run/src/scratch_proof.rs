//! The one proof that lets a writer's scratch `tmp`, which holds its private
//! Git view, be deleted (#4218).
//!
//! The view can be the only copy of a lane's commits and staged work. Every
//! removal of an attempt's `tmp` takes a [`Disposable`], and only [`prove`]
//! makes one, so a caller cannot reach the removal without the host being proven
//! to hold the work. The proof borrows the locks that exclude settlement and
//! guardians, so it cannot outlive them, and the caller removes under the same
//! locks it proved under.
use crate::*;
use provenant_core::AttemptId;
use provenant_os::fs::{Directory, LockGuard};
use std::ffi::OsStr;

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

/// Proof that nothing in the attempt's scratch `tmp` is work the host lacks.
pub(crate) struct Disposable<'a> {
    id: AttemptId,
    _excluded: Option<Excluded<'a>>,
}

impl Disposable<'_> {
    /// The attempt whose scratch this proof covers.
    pub(crate) fn id(&self) -> AttemptId {
        self.id
    }

    /// A proof for a fixture that has no attempt behind it. Production code
    /// cannot call this; a test of a remover's own mechanics can.
    #[cfg(test)]
    pub(crate) fn unchecked_for_fixture(id: AttemptId) -> Disposable<'static> {
        Disposable {
            id,
            _excluded: None,
        }
    }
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

/// Why a view is not disposable.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Settlement has not finished with the view. It decides nothing yet, and a
    /// later pass can.
    Pending,
    /// The view holds work the host lacks, or a person must resume it. No later
    /// pass changes that.
    Outstanding(&'static str),
    /// The view could not be read, which proves nothing.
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
    Disposable(Disposable<'a>),
    Keep(Keep),
}

/// What the attempt directory says about its view, without the locks. Use it to
/// skip work; only [`prove`] authorises a removal.
pub(crate) fn view_status(attempt: &Directory, launched: bool) -> Result<Option<Keep>> {
    // Private Git objects live in the sibling scratch's `tmp` (#3947). A
    // read-only attempt has no binding and nothing to keep, and its linked or
    // loose-mode tmp must stay collectable so GC can report the refusal at its
    // own path instead of aborting the whole census. A launched writer without a
    // binding is not that case: the request decides, and a request that cannot be
    // read keeps the view. A writer that never launched never had a view to bind.
    match attempt.metadata_at(OsStr::new("writer-objects.json"), false) {
        Ok(_) => {}
        Err(error) if error.is_not_found() && !launched => return Ok(None),
        Err(error) if error.is_not_found() => {
            return Ok(match crate::writer::sealed_writer(attempt) {
                Ok(None) => None,
                Err(error) => Some(Keep::Unreadable(error.to_string())),
                Ok(Some(_)) => match crate::plan::temporary_exists(attempt) {
                    Ok(false) => None,
                    Ok(true) => Some(Keep::Outstanding(
                        "the writer has no private Git binding, so its private Git is kept",
                    )),
                    Err(error) => Some(Keep::Unreadable(error.to_string())),
                },
            });
        }
        Err(error) => return Err(error.into()),
    }
    if !crate::plan::temporary_exists(attempt)? {
        return Ok(None);
    }
    Ok(match crate::writer::host_work(attempt)? {
        crate::writer::HostWork::Held => None,
        crate::writer::HostWork::Pending => Some(Keep::Pending),
        crate::writer::HostWork::Outstanding => Some(Keep::Outstanding(
            "the host is not proven to hold the writer's work, so its private Git is kept for recovery",
        )),
        crate::writer::HostWork::Unreadable(error) => Some(Keep::Unreadable(error)),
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

/// Prove the attempt's scratch holds nothing the host lacks. `excluded` is
/// `None` only when the attempt directory is missing, which proves nothing
/// unless the record says the provider never ran.
pub(crate) fn prove<'a>(
    id: AttemptId,
    excluded: Option<Excluded<'a>>,
    record: Option<&AttemptRecord>,
    provider: Provider,
) -> Result<Verdict<'a>> {
    // The proof covers the directory it read, so the id must be that directory's.
    if let Some(excluded) = excluded.as_ref()
        && excluded.attempt.current_path()?.file_name() != Some(OsStr::new(&id.to_string()))
    {
        return Err(RunError::Validation("scratch proof names another attempt"));
    }
    let disposable = |excluded| {
        Verdict::Disposable(Disposable {
            id,
            _excluded: excluded,
        })
    };
    // A sealed marker outranks the record: it is evidence that work was kept.
    if matches!(provider, Provider::Recorded)
        && record.is_some_and(|record| record.provider_launched == Some(false))
        && match excluded.as_ref() {
            Some(excluded) => !crate::writer::retained_marker(excluded.attempt)?,
            None => true,
        }
    {
        return Ok(disposable(excluded));
    }
    if record.is_some_and(uncertain_loss) {
        return Ok(Verdict::Keep(Keep::Outstanding(
            "the attempt's loss is not proven, so its private Git is kept",
        )));
    }
    let Some(excluded) = excluded else {
        return Ok(Verdict::Keep(Keep::Outstanding(
            "without its attempt directory nothing can show what the host holds, so its private Git is kept",
        )));
    };
    let launched = record.is_none_or(|record| record.provider_launched != Some(false));
    Ok(match view_status(excluded.attempt, launched)? {
        None => disposable(Some(excluded)),
        Some(keep) => Verdict::Keep(keep),
    })
}
