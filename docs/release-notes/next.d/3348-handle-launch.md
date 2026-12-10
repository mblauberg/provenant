## Behaviour changes
### Lanes and settlement
- `provenant run --no-wait`, and any local launch that returns a handle except a queue submission, now prepares its lanes in a separate process. The command returns within about five seconds of saving the graph, and ending it no longer interrupts the launch. When preparation is still going, the result has `launching: true` and a later refusal appears in `status` and `wait` instead of the launch output (#3348).
- A launch whose `--head` is not the pull request's current head now fails with the code `head_moved` instead of `invalid_input`. Read the pull request again before retrying (#3348).
