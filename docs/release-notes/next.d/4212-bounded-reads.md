## Fixes
### Lanes and settlement
- `status NAME`, `result NAME`, `wait NAME` and launches no longer slow down as a project accumulates graphs: they probe the names they need instead of listing every graph. `status` gives its stranded-work survey and repair hints two seconds in total and warns `STRANDED_WORK_PARTIAL` when the survey is incomplete. `tick` re-indexes only graphs that changed, and `gc` collects import pins per attempt, so an interrupted pass keeps its progress (#4212).
