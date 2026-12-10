## Fixes
### Lanes and settlement
- `provenant gc` now keeps up with attempt scratch. Scratch of a writer whose work the host branch contains is collected after `gc.idle` instead of waiting for an unprovable grace, one large build tree no longer makes the rest of a pass undecidable, and a pass reads only attempts that still have scratch on disk. Private work of a writer whose import was refused, cancelled or never finished, or that left staged changes, is no longer removed by `gc.scratch_grace`; the report names the cause (#4218).
