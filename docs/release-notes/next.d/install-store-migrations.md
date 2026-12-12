## Fixes
### CLI and install
- Install store migrations are bound to each store schema version. The run cut-over updates the run schema, removes unused attempt columns, and renames persisted attempt artifacts from `handoff.*` to `declaration.*`. Install skips live-attempt enumeration until pending store migrations complete.
