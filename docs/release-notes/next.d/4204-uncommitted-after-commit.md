## Fixes
### Lanes and settlement
- Settlement now reports uncommitted edits even when the writer also committed: a moved `HEAD` no longer hides a dirty worktree, so the lane settles `uncommitted` (or the configured action) instead of `succeeded`. (#4204)
