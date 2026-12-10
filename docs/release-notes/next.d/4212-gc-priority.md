## Behaviour changes
### Lanes and settlement
- `provenant gc --apply`, and the sweeps Provenant starts itself, now run at a lower CPU priority, so collection gives way to lanes and builds on a busy host (#4212).
