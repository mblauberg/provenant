## Fixes
### Lanes and settlement
- `provenant status` and `provenant wait` now say in human output when a note queued with `provenant steer` was not delivered because the lane had already finished, was stopped or could not resume its session. Before, only the JSON steering state showed it, so a note to a lane that then finished successfully looked accepted. The line names the cause and the remedy: start a new run with the note. The note's text is never shown.
