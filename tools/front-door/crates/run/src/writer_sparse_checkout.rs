use std::{collections::HashSet, path::Path};

use crate::Result;

pub(crate) fn sparse_checkout_paths(
    git: &Path,
    repo: &provenant_confinement::repo::VerifiedRepo,
) -> Result<HashSet<Vec<u8>>> {
    let config = crate::objects::execute_bounded(
        git,
        repo.private_git_dir(),
        repo.root_path(),
        &[
            "config".into(),
            "--type=bool".into(),
            "--default=false".into(),
            "core.sparseCheckout".into(),
        ],
        None,
        crate::objects::Execution::default(),
    )?;
    if config.strip_suffix(b"\n") != Some(b"true") {
        return Ok(HashSet::new());
    }
    let flags = crate::objects::execute_bounded(
        git,
        repo.private_git_dir(),
        repo.root_path(),
        &["ls-files".into(), "-t".into(), "-z".into()],
        None,
        crate::objects::Execution::default(),
    )?;
    Ok(flags
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let (flag, path) = entry.split_first()?;
            (*flag == b'S' || *flag == b's')
                .then(|| path.strip_prefix(b" ").unwrap_or(path).to_vec())
        })
        .collect())
}

pub(crate) fn filter_sparse_checkout_paths(
    paths: Vec<Vec<u8>>,
    sparse: &HashSet<Vec<u8>>,
) -> Vec<Vec<u8>> {
    paths
        .into_iter()
        .filter(|path| {
            !sparse
                .iter()
                .any(|entry| entry == path || (entry.ends_with(b"/") && path.starts_with(entry)))
        })
        .collect()
}
