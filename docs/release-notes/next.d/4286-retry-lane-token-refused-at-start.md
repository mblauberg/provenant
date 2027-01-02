## Fixes
### Lanes and settlement

- Separate a lane access token refused at start before doing any work (`lane_token_refused`) from one lost mid-run (`lane_token_lost`). A refused lane re-reads the account's current token and retries once in a fresh session on the same route (reader or writer, pinned or not), then settles once for the chair if refused again without looping; a token lost after work began keeps its handoff path (#4286).
