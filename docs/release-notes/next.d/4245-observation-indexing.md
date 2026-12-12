## Fixes
### Fabric

- Graph saves leave shared observation indexing to the host tick. A durable marker and per-graph cursor let the tick replay every committed checkpoint while skipping settled graphs. (#4245)
