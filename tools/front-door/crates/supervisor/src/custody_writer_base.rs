use super::*;

impl WriterReservation {
    /// The launch base when this reservation still belongs to the same verified
    /// worktree, Git directory and branch. The reservation format stays private.
    pub fn writer_base(
        &self,
        slot: &Directory,
        worktree: &Directory,
        git: &Directory,
        branch: &str,
    ) -> Result<Option<GitOid>> {
        let attempt_name = self.scope.attempt.to_string();
        let attempt = slot.open_verified_directory(OsStr::new(&attempt_name))?;
        let reservation: Reservation = read_record(&attempt, "reservation.json", RECORD_LIMIT)?;
        validate_anchor(&attempt, &reservation)?;
        if reservation.scope != self.scope {
            return Err(CustodyError::InvalidRecord);
        }
        let worktree = worktree.metadata()?;
        let git = git.metadata()?;
        match &reservation.binding {
            StoredWriterBinding::Worktree {
                worktree_device,
                worktree_inode,
                git_device,
                git_inode,
                branch: recorded_branch,
                base,
                ..
            } if worktree.device == *worktree_device
                && worktree.inode == *worktree_inode
                && git.device == *git_device
                && git.inode == *git_inode
                && recorded_branch == branch
                && self.branch.as_deref() == Some(recorded_branch) =>
            {
                Ok(Some(*base))
            }
            _ => Err(CustodyError::InvalidRecord),
        }
    }
}
