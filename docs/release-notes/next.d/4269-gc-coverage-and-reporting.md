## Fixes
### Lanes and settlement

- `provenant gc` recognises work in the fetched default branch as landed even when GitHub does not answer (#4269).
- A `provenant gc` preview reads worktrees for its whole time budget instead of two seconds, finds which branch holds a commit quickly in repositories with thousands of refs, and reports how many worktrees it did not reach (#4269).
- Settled scratch too large for one pass no longer stops `provenant gc` from reaching worktrees and other data (#4269).
- `provenant gc` gives the reason each worktree was kept, including a Git lock whose holder has gone and the command that releases it, and lists settled scratch that it cannot prove safe to delete (#4269).
- `gc.projects.*.keep_paths` now protects a path inside a worktree or its build output and a pattern for a remote branch, as well as the worktree itself, in every kind of clean-up (#4269).
- Clean-up no longer deletes a bare Git repository inside build output, or a worktree with edits hidden by `assume-unchanged` or `skip-worktree`. It checks a worktree again just before deleting it and pins its commit first (#4269).
