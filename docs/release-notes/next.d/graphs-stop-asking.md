## Breaking changes

### Pipelines and graphs

- Graphs no longer post requests; they pause or settle blocked with a typed cause that `status` and `wait` show. Resume with `retry` (for a loop, `--extend loop.NODE.rounds=N`) or end with `stop`. Rename a land policy of `ask` to `chair` in `graph.land` (the old value warns). Queue `accept` is now `retry GRAPH --queue-control accept ... --brief REASON`, not `answer`. The `review-repair` scope gate settles blocked with `owner_decision` and is not approved in place; a stored graph with a `decide` node is left unchanged, listed as unverified by the store migration, and retired with `provenant retire`.
