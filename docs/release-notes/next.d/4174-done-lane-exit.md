## Fixes
### Lanes and settlement
- A lane that has declared done now settles as succeeded when its provider stays alive and quiet, for example while OpenCode waits on a background shell job. After `lanes.done_exit_grace_seconds` (default 45) Provenant stops the provider, warns `LANE_EXIT_AFTER_DONE_FORCED` and completes the attempt from its declaration (#4174).
- OpenCode lanes now get the pinned `provenant` launcher that Codex and Claude lanes have, so `provenant declare` from an isolated OpenCode lane reaches its own attempt (#4174).
- A done-exit stop now settles with the new `completed_after_done` settlement class. Without it, the store refused a success whose provider exited on a signal, and the lane stayed running.
- One exit rule now covers both publishing and reading a lane decision. A lane that a done-exit or token-budget stop ended after a valid `done` declaration still publishes as review when writer validation vetoes the success. The done-exit stop no longer clears a failure cause the decoder found, such as an identity mismatch.
