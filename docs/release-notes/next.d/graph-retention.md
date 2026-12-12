## Behaviour changes
### Pipelines and graphs

- Settled graph journals are collected after `domains.fabric.graph.retention_days` (default 3 days; formerly `gc.graph_checkpoint_days`, default 90) only when the run store proves no live or custody-pending attempt names them. An unreadable graph follows the same rule. Peer-hosted graphs stay while their origin release is unproven; the peer protocol has no durable release receipt yet. (#4241)
- `provenant retire graph:ID` deletes the graph under its lock instead of copying it to `retired/`, and its name stays reserved. Existing `retired/` copies are collected after the same age only when their graph references can be proved clear.
- Landing approval collection reads only review graphs last written after the head commit, so an old unreadable graph no longer logs "unsupported schema version" or fails a landing. (#4241)
