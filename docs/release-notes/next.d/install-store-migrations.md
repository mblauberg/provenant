## Fixes
### CLI and install
- Install checks each store migration with candidate code before publishing the binary or stopping an agent. The run-store cut-over migrates schema 17 to 18 while preserving attempt rows, removes unused columns and renames persisted `handoff.*` artifacts to `declaration.*`; older run-store bases remain unsupported. #4252
