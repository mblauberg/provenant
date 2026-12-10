## Behaviour changes
### Lanes and settlement
- The daily collection that `provenant tick` starts now runs at a lower CPU priority, so it gives way to lanes and builds on a busy host. Low-space sweeps and `provenant gc` keep their priority (#4212).
