## Fixes
### Lanes and settlement
- `provenant wait` on a healthy running writer lane no longer keeps a core busy. Each pass over an accepted attempt opened and closed a launch window and saved the graph, and the wait woke on its own writes about three times a second. Observing an accepted attempt now opens no launch window, and saving a checkpoint that has not changed publishes nothing: no event, no rewritten checkpoint or reservation.
