## Fixes
### Accounts, quota and routing

- Report `signed_in` from verified `agy`, `codex` and `cursor` quota probes (and `signed_in = false` on signed-out `agy` probes) so a fresh successful probe after re-authentication clears retained `account_mismatch` readiness records.
