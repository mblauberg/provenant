## Behaviour changes
### Lanes and settlement
- `provenant run --no-wait`, and any launch that returns a handle, now prepares its lanes in a separate process. The command returns within about five seconds of saving the graph, and ending it no longer interrupts the launch. When preparation is still going, the result has `launching: true` and a later refusal appears in `status` and `wait` instead of the launch output (#3348).
