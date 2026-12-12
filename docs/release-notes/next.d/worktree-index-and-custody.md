## Fixes
### Lanes and settlement
- A lane commit made through a private index now converges the checkout's own
  index to the new commit when it still holds the parent tree, so the next
  host-side commit cannot silently revert the lane's work. (#4202, #4159)
- A worktree registration with no `gitdir` backlink is reported and protected
  instead of refusing every writer launch; the warning names the registration
  and `git worktree prune`. (#4198)
- `provenant worktree remove` no longer hits the preview entry limit on declared
  ignored output such as `target/` or `node_modules/`. (#4206)
- Remote branch retirement holds the branch slot gate across its custody check
  and delete, so a writer that acquires the branch in between is named and the
  branch is kept. (#4133)
- Host cleanup Git no longer forwards `GH_TOKEN` or `GITHUB_TOKEN` to Git or its
  hooks; configured helpers and SSH agent authentication remain available to Git.
  A remote that relies only on those environment tokens stays pending for retry. (#4252)
- Graph stop now cancels a node that is still preparing its launch, including a
  held Git fetch, instead of waiting out its timeout. (#4149)
