//! The private-view integrity decision settlement holds for review (#4170).
use super::short_branch;
use provenant_core::GitOid;

/// The lane's private Git view against the host's bound branch: a typed
/// integrity finding settlement holds for review under every policy (#4170).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrivateViewFinding {
    /// The bound branch moved in the host repository while the private view's
    /// sealed head is still the launch base: the lane's Git wrote the host.
    Bypassed { note: String },
    /// The bound branch moved and the private view's head is not recorded, so
    /// the host cannot show the commits came through the view. Fails closed.
    Unverified { note: String },
}

/// Decide the private-view finding from the bound branch's tip at launch and
/// now, the private view's sealed head and the launch base. An unmoved bound
/// branch, or a private head that moved from base, is no finding: settlement
/// imports that head through the view.
pub(crate) fn private_view_finding(
    branch: &str,
    at_launch: Option<GitOid>,
    now: Option<GitOid>,
    private_head: Option<GitOid>,
    base: GitOid,
) -> Option<PrivateViewFinding> {
    if now == at_launch {
        return None;
    }
    let branch = short_branch(branch);
    let tip = now.map_or_else(|| "a deleted ref".to_owned(), |tip| tip.to_string());
    match private_head {
        Some(head) if head != base => None,
        Some(_) => Some(PrivateViewFinding::Bypassed {
            note: format!(
                "the lane's Git bypassed its private view: bound branch {branch} moved to {tip} in the host repository while the private view stayed at its launch base {base}, so those commits are not the lane's harvested head"
            ),
        }),
        None => Some(PrivateViewFinding::Unverified {
            note: format!(
                "bound branch {branch} moved to {tip} in the host repository and the lane's private-view head is not recorded, so the host cannot show the lane's Git used its private view"
            ),
        }),
    }
}
