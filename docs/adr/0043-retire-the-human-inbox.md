# ADR 0043: Retire the human inbox

**Status:** Accepted

## Context

A chair could post a request with `provenant ask`, the owner answered it with
`provenant answer`, and graphs filed requests of their own for exhausted loops,
decide nodes, pauses, lands and delivery parks. Answers reached the chair through
Fabric mail and a tool-event hook in each provider, and the Console app had an
inbox window. The mechanism needed its own store tables, peer frames, hook rows
and Console destination, and `steer` and `chair message` were implemented
inside it. The same information already reaches the owner through chat, the
chair's session summary and the tracker.

## Decision

Provenant stays lightweight: it orchestrates lanes and does not carry a second
channel to the owner. Remove `ask`, `inbox` and `answer`, the tool-event hooks
that delivered answers, and the Console inbox. A chair or lane that needs the
owner says so in chat, lists the item in the session summary `needs_you` (free
text) and the tracker issue, and carries on with the reversible default. A lane
that cannot continue declares `blocked` with `blocked_on: owner_decision`.

Graphs never file requests. A node that needs the owner pauses or settles blocked
with a typed cause, and the owner resolves it with `retry` or `stop`. Specifically:

- Land policy `ask` is renamed `chair`: the node waits for the chair's own land.
  An old `"ask"` value warns.
- The `review-repair` scope gate is evaluated by the host and settles blocked with
  `owner_decision` when the design is out of scope or a one-way door. No verb
  approves it in place.
- Delivery-queue `accept` is carried by `retry GRAPH --queue-control accept ... --brief REASON`.

`steer`, `chair message` and remote placement with `--host` stay. Every lane
control goes through one control path: one `ControlService` and one peer control
frame, with operations recorded under the `control_v1` ledger tag. A new control
extends that path and adds no parallel mechanism. Fabric mail (`identity.inbox`,
chair mail) is not the human inbox and stays. See the
[Fabric spec](../specs/fabric.md#control-messages) and
[lane lifecycle](../runbooks/lane-lifecycle.md#steering).

## Consequences

- The owner can no longer answer asynchronously from a phone or the Console. Replies
  go through chat.
- Open requests are dropped on upgrade. Back up with the old binary first:
  `provenant inbox --all-projects --state all --json`.
- A steer whose reply was lost across the upgrade may be delivered once more,
  because the old ledger rows are dropped.
- The control frame has a new protocol number. A peer on an older release refuses
  `steer` until upgraded, so upgrade hosts together.
- A stored graph whose sealed plan has a `decide` node (a `review-repair` graph
  that reached its scope node) is left unchanged, named as unverified by the store
  migration, and retired with `provenant retire`.
- This is a breaking change and ships in a minor release.
