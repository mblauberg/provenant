## Behaviour changes
### Lanes and settlement
- `provenant fabric claim verify branch:NAME` now reports `holder_state`, the state of the attempt that holds the branch, whichever session launched it. A settled attempt stays the recorded holder, so read `holder_state` before treating a branch as busy (#4212).
