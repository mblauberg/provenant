## Fixes
### Lanes and settlement
- Removing a merged worktree no longer fails at the entry limit when the excess is declared ignored output such as `target/` or `node_modules/`; declared output is measured with the limits removal actually uses. (#4206)
