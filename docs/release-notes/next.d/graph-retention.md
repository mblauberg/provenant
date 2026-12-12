## Behaviour changes
### Pipelines and graphs

- Settled graph journals are disposable. `gc` deletes a settled graph's checkpoint, prompt blobs, event log and markers after `domains.fabric.graph.retention_days` (default 3 days; formerly `gc.graph_checkpoint_days`, default 90). A graph that is live or referenced by a live lane is never touched, and an unreadable graph is deleted at the same age. (#4241)
- `provenant retire graph:ID` deletes the graph under its lock instead of copying it to `retired/`, and its name stays reserved. Existing `retired/` copies are collected after the same age.
- Landing approval collection reads only review graphs last written after the head commit, so an old unreadable graph no longer logs "unsupported schema version" or fails a landing. (#4241)
