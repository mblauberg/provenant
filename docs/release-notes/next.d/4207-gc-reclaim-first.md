## Fixes
### Lanes and settlement
- `provenant gc` now reclaims attempt scratch first on every pass, whatever its saved cursor, so a pass under the disk floor always frees bytes instead of spending its budget on branch retirement and scans. The cursor is kept per project scope and resumes across the pressure and full sweeps. A sweep that reaches its budget stops retiring refs quietly instead of warning `durable retirement authority could not be read or advanced` for each remaining ref (#4207).
