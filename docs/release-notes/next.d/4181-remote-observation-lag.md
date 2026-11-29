## Fixes
### Fabric
- `wait` and named `status` or `output` reads now observe a finished remote attempt within seconds instead of leaving it to the tick. A reader wake for a subject with an attempt on a peer gets `domains.wait.remote_advance_budget_ms` (default 10000), still bounded by the read's deadline, and one healthy peer probe now serves the exchanges that follow it for `domains.fabric.peer_probe_reuse_ms` (default 30000). A peer success whose result read fails in transit is now observed again instead of being recorded as a failure for a missing result (#4181).
