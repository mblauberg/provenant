## Fixes

### CLI and install

- A `wait --pr` whose repository lookup was rate-limited or failed at the start
  now retries it, after any reset, instead of staying blind until it times out.
