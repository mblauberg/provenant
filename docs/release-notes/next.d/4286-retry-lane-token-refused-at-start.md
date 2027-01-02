## Fixes
### Lanes and settlement

- Separate a lane access token refused at start before doing any work (`lane_token_refused`) from one lost mid-run (`lane_token_lost`). A refused lane re-reads the account's current token and retries once in a fresh session on the same applied model and account (reader or writer, pinned or not), then settles once for the chair if refused again without looping even under an `on_stop` override; any writer work (including uncommitted edits) upgrades to `lane_token_lost` with its mid-run reason and keeps its handoff path. Bumps `LIVE_RECORD_FORMAT` to 19 (#4286).
