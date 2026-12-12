## Fixes
### Lanes and settlement
- `reconcile --abandon` now releases an attempt whose worktree was already pruned when its recorded writer head is reachable from a remote-tracking ref, warning `ABANDON_WORKTREE_REMOVED` with the missing path and the ref. With no recorded head, no host repository, or a head no remote carries it still refuses, naming why. (#4158)
