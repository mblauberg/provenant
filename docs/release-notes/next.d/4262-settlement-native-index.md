## Fixes
### Lanes and settlement
- A committed writer no longer reports a sibling’s published work as uncommitted. Settlement preserves host staging, including a deletion staged before recovery. If the index cannot follow the branch safely, status explains how to check it. #4262 #4267
