## Fixes
### CLI and install
- One typed error contract: `CommandError::new` and warnings take typed next steps only, the ci-patch command's separate error type is folded into `CommandError`, and exhausted forge quota reports the one transient `FORGE_QUOTA_EXHAUSTED` code on every path. (#4131)
