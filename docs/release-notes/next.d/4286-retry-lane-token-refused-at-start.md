## Fixes
### Lanes and settlement

- Separate a lane access token refused at start before doing any work (`lane_token_refused`) from one lost mid-run (`lane_token_lost`). A refused lane re-reads the account's current token and starts once more with the same configuration in a fresh session (reader or writer, pinned or not, without excluding the refused model), then settles once for the chair if refused again without looping even under an `on_stop` override. A writer reruns its original brief only with positive evidence of no work (no stream work, no declaration, a completed clean uncommitted-files check, and an unchanged head); otherwise it upgrades to `lane_token_lost` with its mid-run reason and keeps its handoff path. Bumps `LIVE_RECORD_FORMAT` to 19 (#4286).
