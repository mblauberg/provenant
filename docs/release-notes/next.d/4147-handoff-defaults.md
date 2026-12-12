## Fixes
### Lanes and settlement
- A lane declaration that omits `schema_version`, `note`, `remaining`, `decisions` or `verify` is now accepted with host defaults and a `HANDOFF_PARSE_NOTICE` advisory instead of settling `review_required` as malformed. `status` is still required, and a field that is present but invalid still rejects the declaration. (#4147)
