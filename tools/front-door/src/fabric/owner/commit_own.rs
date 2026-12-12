//! Preserve shared edits whose ownership cannot be established.
use super::*;

/// Inspect a finished shared child's checkout without staging ambiguous edits.
pub(super) fn commit_shared_child(
    owner: &mut BoundGraphOwner<'_>,
    store: &provenant_run::RunStore,
    call: &provenant_run::Request<'_>,
    attempt: &provenant_records::run::AttemptRecord,
) -> Result<Option<String>, FacadeError> {
    let request = store.request(attempt.attempt_id, call).map_err(run_error)?;
    let Some(expected) = request.task.access.shared_worktree.as_ref() else {
        return Ok(None);
    };
    let corrupt = |detail: String| FacadeError::StateCorruptDetail { detail };
    let writer = request
        .task
        .writer
        .as_ref()
        .ok_or_else(|| corrupt("shared child request has no writer checkout".into()))?;
    let current = provenant_cli::fabric::inspect_checkout_subject(
        &owner.factory.context.roots,
        &writer.worktree,
    )
    .map_err(|error| {
        corrupt(format!(
            "inspect shared checkout {}: {error}",
            writer.worktree.display()
        ))
    })?;
    if current.as_ref() != Some(expected) {
        return Err(corrupt(format!(
            "shared checkout {} is no longer the one the child was admitted to",
            writer.worktree.display()
        )));
    }
    // A scope is an advisory scheduling hint, not evidence that the child
    // produced the current bytes. In particular, pre-existing or concurrent
    // changes inside it are indistinguishable from the child's edits.
    if let Some(warning) = ambiguous_warning(&writer.worktree)? {
        warn(warning.clone());
        owner.launch_warnings.push(warning);
    }
    Ok(None)
}

fn ambiguous_warning(worktree: &std::path::Path) -> Result<Option<Warning>, FacadeError> {
    let status = delivery_git_output(worktree, &["status", "--porcelain=v1", "-uall"])
        .map_err(FacadeError::io)?;
    if !status.is_empty() {
        let code = WarningCode("OWN_COMMIT_AMBIGUOUS");
        let detail = delivery_hygiene_text(&String::from_utf8_lossy(&status), 2048);
        let warning = Warning::new(
            code,
            format!(
                "OWN_COMMIT_AMBIGUOUS: shared edits were left for the parent to commit: {detail}"
            ),
            provenant_records::warning::detected_source(code),
        );
        return Ok(Some(warning));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn shared_edits_remain_untouched_when_ownership_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let git = |args: &[&str]| provenant_os::fixture::run_git(repo, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        fs::write(repo.join("claimed"), "base").unwrap();
        fs::write(repo.join("sibling"), "base").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write(repo.join("claimed"), "ambiguous").unwrap();
        fs::write(repo.join("sibling"), "sibling").unwrap();
        fs::write(repo.join("untracked"), "new").unwrap();
        git(&["add", "sibling"]);
        let head = git(&["rev-parse", "HEAD"]);
        let index = git(&["diff", "--cached", "--binary"]);
        let warning = ambiguous_warning(repo).unwrap().unwrap();
        assert!(warning.message.contains("claimed"));
        assert!(warning.message.contains("sibling"));
        assert!(warning.message.contains("untracked"));
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        assert_eq!(git(&["diff", "--cached", "--binary"]), index);
        assert_eq!(
            fs::read_to_string(repo.join("claimed")).unwrap(),
            "ambiguous"
        );
        assert_eq!(fs::read_to_string(repo.join("sibling")).unwrap(), "sibling");
        assert_eq!(fs::read_to_string(repo.join("untracked")).unwrap(), "new");
    }
}
