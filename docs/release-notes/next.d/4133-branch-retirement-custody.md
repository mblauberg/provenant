## Fixes
### Git and safety
- Branch retirement now holds the branch slot's admission gate across its custody check and the remote deletion, and names a writer that acquired the branch in between; that branch survives instead of being deleted under a live writer. (#4133)
