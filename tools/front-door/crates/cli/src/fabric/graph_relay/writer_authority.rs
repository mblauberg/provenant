//! Parent-worktree authority for nested writer admission: one checkout
//! incarnation per lane, named checks, and one refusal code.
use super::Context;
use provenant_fabric_runtime::relay::ServiceError;
use serde_json::json;

pub(super) fn same_path_at_checkout(
    candidate: &str,
    expected: &str,
    cwd: &std::path::Path,
) -> bool {
    let candidate = std::path::Path::new(candidate);
    let candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let expected = std::path::Path::new(expected);
    candidate == expected
        || candidate
            .canonicalize()
            .ok()
            .zip(expected.canonicalize().ok())
            .is_some_and(|(candidate, expected)| candidate == expected)
}

/// Which parent-authority check refused a nested writer. The code stays
/// `writer_parent_required`; the check names the failing rule and the next
/// step names the supported path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriterCheck {
    IdentityInvalid,
    InspectionFailed,
    IncarnationChanged,
    NoParentAuthority,
    NotOwnerWorktree,
    ParentPathDiffers,
    ProvisionFlag,
    WriterResolve,
}

impl WriterCheck {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::IdentityInvalid => "identity_invalid",
            Self::InspectionFailed => "inspection_failed",
            Self::IncarnationChanged => "incarnation_changed",
            Self::NoParentAuthority => "no_parent_authority",
            Self::NotOwnerWorktree => "not_owner_worktree",
            Self::ParentPathDiffers => "parent_path_differs",
            Self::ProvisionFlag => "provision_flag",
            Self::WriterResolve => "writer_resolve",
        }
    }

    const fn next(self) -> &'static str {
        match self {
            Self::NoParentAuthority | Self::NotOwnerWorktree | Self::ParentPathDiffers => {
                "omit worktree to provision a new checkout"
            }
            Self::ProvisionFlag => "omit provision_worktree; the host derives it",
            Self::WriterResolve => {
                "check the parent checkout registration and the graph integration base"
            }
            Self::IdentityInvalid | Self::InspectionFailed | Self::IncarnationChanged => {
                "relaunch from a running parent lane"
            }
        }
    }
}

pub(super) fn writer_refused(
    check: WriterCheck,
    message: impl Into<String>,
) -> ServiceError {
    let message = message.into();
    ServiceError::Cli {
        code: "writer_parent_required".into(),
        message: format!(
            "writer parent authority refused ({}): {message}; next: {}",
            check.as_str(),
            check.next()
        ),
        data: json!({"check": check.as_str(), "next": check.next()}),
    }
}

pub(super) fn verify_live_sealed_worktree(
    context: &Context,
    sealed: &provenant_records::custody::Subject,
) -> Result<String, ServiceError> {
    let identity = sealed.worktree_identity().ok_or_else(|| {
        writer_refused(
            WriterCheck::IdentityInvalid,
            "sealed parent worktree identity is invalid",
        )
    })?;
    let current = crate::fabric::inspect_checkout_subject(
        &context.roots,
        std::path::Path::new(&identity.path),
    )
    .map_err(|error| writer_refused(WriterCheck::InspectionFailed, error.to_string()))?;
    if !crate::run::nested_authority::same_worktree_incarnation(Some(sealed), current.as_ref()) {
        return Err(writer_refused(
            WriterCheck::IncarnationChanged,
            "parent worktree incarnation changed after launch",
        ));
    }
    Ok(identity.path)
}
