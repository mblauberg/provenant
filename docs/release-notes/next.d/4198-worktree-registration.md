## Fixes
### Git and safety
- A worktree registration Git cannot resolve, such as an interrupted `git worktree add` with no `gitdir` backlink, is reported with a warning and stays protected by name instead of refusing every launch in the project; `git worktree prune` clears it. A refusal still names the anchor path and stage. (#4198)
