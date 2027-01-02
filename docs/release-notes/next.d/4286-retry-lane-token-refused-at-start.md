## Fixes
### Lanes and settlement

- Promote `lane_token_lost` to `lane_token_refused` only once at final settlement when the final outcome is `auth_required`, stdout is present and complete with no stream work, there is no quota evidence, and (for a writer) there is no declaration, a completed clean uncommitted-files check and an unchanged head; anything missing, unknown or conflicting keeps `lane_token_lost`. A refused lane re-reads the account's current token and starts once more with the same configuration in a fresh session (without excluding the refused model), then settles once for the chair even under an `on_stop` override; peer-submission receiver graphs defer the retry to the origin graph. Bumps `LIVE_RECORD_FORMAT` to 19 (#4286).
