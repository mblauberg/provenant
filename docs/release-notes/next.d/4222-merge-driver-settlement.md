## Fixes
### Lanes and settlement
- Settlement now publishes a diverged lane even when the host repository configures `merge.*.driver`, instead of recording the finished work as failed. The host merge replaces every configured driver (one with an empty name included) with a failing command and turns off `merge.renormalize`, so no driver or filter can run. A path that names a driver and changed on both sides now conflicts, keeping the lane's commits, and a repository that relies on `merge.renormalize` conflicts on line-ending changes (#4222).
