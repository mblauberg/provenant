## Additions
### Fabric
- A peer entry accepts `upgrade` and `events` booleans: `upgrade = false` keeps that host at a fixed version and `events = false` leaves it out of the event fan-out. Both default to true, and `provenant hosts` reports each peer's value with the setting's source. (#4244)
