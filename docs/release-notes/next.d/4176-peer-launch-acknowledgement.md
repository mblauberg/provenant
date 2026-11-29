## Fixes
### Fabric
- A graph launch that a peer accepted is now recorded from its receipt even when the first read of the new attempt fails, so the origin no longer counts it as a timed-out launch and replays it until `launch_retry_exhausted`. An accepted attempt whose host then reports its reference missing or rejected blocks with `observation_refused` and keeps the reference instead of staying running for good. A peer reader launch with less than `domains.fabric.peer_launch_floor_ms` (default 5000) left in a pass now waits for a later pass instead of spending a launch retry (#4176).
