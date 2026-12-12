## Additions
### Lanes and settlement
- Writer lanes can run the targeted builds, tests and generators their changes need. Set `[knobs] lanes.builds` to `allowed`, `targeted` (default) or `off` to guide their local work. (#4141)
- Lane provider processes now receive the resolved host build admission settings and state path, so provider-spawned commands can use `provenant admit build --lock-only` to share the host cap.
- Projects can declare cache directories and environment names for lanes; accepted paths are shared with confined writers and readers. (#3670)
- Build slot cleanup consults scoped occupancy when the host process census is incomplete, while retaining unresolved occupant checks. (#3896)
