## Fixes

### Pipelines and graphs

- Graph upgrades migrate progress retained in dependency snapshots and retired expansions, and validate cancelled graphs and pending publication intents through the runtime view. An unreadable graph keeps its bytes and reports its error code while other graphs upgrade. Settled graphs refuse queued steers even when a blocked node retains a live attempt. (#4236)
