## Behaviour changes
### Lanes and settlement

- The daily clean-up now collects whatever the free space. It used to stop without collecting, and record itself as complete, on any host with more free than `gc.free_floor`, so the first sweep after this release may remove a backlog; `provenant gc --dry-run` lists it first (#4269).
- The daily clean-up removes only worktrees and branches that Provenant made. It lists the others with their size; `provenant gc --apply` still collects them (#4269).
- `provenant gc` keeps a worktree that Provenant made while its files are newer than `gc.idle` or its branch has an open pull request. When it removes one whose work has not landed, the branch stays (#4269).
- `provenant gc` keeps a worktree with initialised submodules; use `provenant worktree remove` (#4269).
- Every applied clean-up appends what it removed, and why, to `gc/removed.jsonl` in the state directory (#4269).
