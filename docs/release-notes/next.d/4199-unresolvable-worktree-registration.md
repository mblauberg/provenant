## Fixes

### Git and safety

- A worktree registration that names no checkout, such as one left by an interrupted `git worktree add`, no longer refuses every writer launch on the host. Launches warn with `HOST_INVENTORY_INCOMPLETE` and suggest `git worktree prune`. Every confinement anchor refusal now names its path and stage. (#4199)
