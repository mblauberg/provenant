# Lane lifecycle
Owner: run and Fabric maintainers
Anchor: docs/specs/run.md, docs/specs/fabric.md

Start an approved writer with the `implement` template (`deliver` for the
composite through CI, review and landing), inspect `--explain`, then submit
without it. A worktree's owning lane decides who else writes in it; authorised
writers share its occupancy lease. Independent slices use separate worktrees
and integrate into one branch before full review. Mechanism (confinement,
custody, settlement, priorities) is in the [run spec](../specs/run.md) and
[supervisor spec](../specs/supervisor.md); templates are in
[routing and templates](routing-and-templates.md).

## Launch refusals

A refusal names its cause and repair. These rules sit behind them.

- After any worktree refusal run `provenant worktree doctor PATH`: it only
  observes, and reports the state, the reason and one suggested command. A
  checkout with no lane owner record may have been made outside Provenant:
  check custody, then pass `--worktree PATH` explicitly.
- A nested writer may share its parent's exact live checkout, edits included.
  Independent work gets a separate checkout. Dirty trees and retained import
  fences protect ordinary reuse; a clean worktree from a terminal lane is reused.
- `write_scope` path claims are advisory: they warn the owning lane about
  overlaps and refuse nothing. Commit only owned paths with
  `git commit -- <owned paths>`; Git serialises commits through `index.lock`.
  In shared worktrees, settlement excludes a sibling's path only while its
  reservation and stable private view prove the path committed and clean;
  otherwise it remains uncommitted work.
  For a shared child with `--commit own`, the observer leaves ambiguous edits
  for the parent and emits `OWN_COMMIT_AMBIGUOUS`. A path claim alone does not
  establish which writer made an edit.
- Removal and GC need exclusive occupancy with no live holders. Never discard a
  live holder's worktree or delete its lease to bypass custody.
- Linux has no enforcing sandbox backend, so a selected enforcing profile fails
  rather than running unconfined. Each lane resolves a
  [sandbox mode](configuration.md#lane-sandbox-mode); `status` shows
  `sandboxed(<source>)` on sandboxed lanes.

## Delivery

After a settled writer without delivery:

```sh
provenant lane deliver NAME/NODE#N --deliver pr     # none | push | integrate:BRANCH | pr
```

It refuses a dirty checkout, changed head or live custody; repeating a
successful delivery returns its receipt. Default and primary checkout branches
require `pr`. An integration target must already exist and be checked out
nowhere, the delivering lane's worktree included; conflicts leave checkouts and
refs intact. Failed and cancelled lanes keep their worktrees.

- Publishing from a writer is on by default and gives it your GitHub
  credential. Set `lanes.publish` to `false` to withhold it, so the chair publishes
  through host-side delivery. The provider receipt's `github_credential` names
  the identity, source and delivery each lane got.
- An advisory `gh` deny list (`deny_verbs`, `deny_labels`) goes in
  `projects/PROJECT_ID/github.json` under the state root; matching calls warn
  and continue. The lane's `gh` warns every `lanes.gh_budget` calls and never
  stops one.
- A lane's pull requests follow `lanes.pr` (default `allowed`; the deliver template declares `pr_policy = "never"` for its writers). `never` makes the lane's `gh`
  refuse PR mutations and forge writes; `draft` adds `--draft` to `pr create`,
  permits edit, close, comment and review, and refuses other PR writes and forge
  writes. Both refuse unknown PR subcommands until classified; `allowed` forwards
  unchanged. The policy also applies when `lanes.publish=false`; an unsandboxed
  lane can still access ambient host credentials. Set it with
  `provenant config set lanes.pr draft` or `--set attempt.pr=allowed`. The value
  and its source appear
  in the preamble, launch receipt and `run --explain`. `provenant pr open` is a
  host operation for a settled attempt (see [GitHub workflow](github-workflow.md#branch-commit-pull-request)).
- Writers follow `lanes.ci_scope` (default `none`: push and report, and the chair
  runs CI once for the batch). Pass `--set attempt.ci_scope=targeted` (or `full`)
  for a lane that must wait for CI. `run --explain` shows both values and their
  sources.
- Missing GitHub tools, a failed login lookup or an access restriction warn;
  ordinary lane work continues without publishing credentials.

## Lane verification

Writer lanes run the checks and generators their change needs. The advisory
`[knobs] lanes.builds` policy is `targeted` by default; `allowed` permits wider
builds and `off` leaves builds and tests to the chair and CI. The project's
`verify.lane` port supplies commands, scopes and their source in the preamble
and launch receipt. Git hooks remain part of commit and push.

## Recovery

Read `status TARGET`, `output TARGET` and `trace TARGET` before replacing work,
address the recorded cause, and never launch a second writer while custody is
uncertain or reset a worktree with edits. Inspect the persisted queue and graph
before retrying: a saved graph may already own the claimed item.

| Intent | Command |
| --- | --- |
| Resume unfinished work | `provenant retry GRAPH` keeps completed outputs and reconciles uncertain launches under their recorded identity. |
| Retry a node | `provenant retry GRAPH/NODE`, optionally `--brief TEXT` for a replacement brief; review and land gates still apply. |
| Fall back to another route | Configured routes handle a typed unavailability once custody release is confirmed; an uncertain handoff blocks the switch. |
| Start fresh | A new `--name`. The same input under the same name finds its graph; changed input starts `NAME-2`. |
| Settle an unlaunched or stuck attempt | `provenant reconcile TARGET` after resolving any reported cause; it queues settlement in the background. |

- `stop TARGET` stops a subtree and reports the request pending until the
  launcher lets go. Started attempts are immutable; `edit` changes unstarted
  nodes only.
- A fenced import names the retained attempt and an explicit abandonment
  command. Abandonment keeps the private Git evidence but stops automatic
  import, so recover that work by hand. For a retained queued lane that never
  dispatched, run `provenant reconcile --abandon NAME/NODE#N --reason TEXT`; it
  refuses attempts with process evidence, a fence or worktree custody.
- A lane whose guardian dies before publishing an exit can leave its recorded
  process tree holding an admission slot or repository lock. `provenant reconcile
  TARGET` ends the recorded provider and descendants under writer exclusion after
  proving the guardian gone, then settles the attempt. When the guardian publishes
  a cleanup observation, `status` names the observed PIDs and custody writer-lock path;
  an open descriptor alone leaves ownership unproven. Arbitrary repository
  locks and unrecorded detached processes may not be reported, especially if
  the guardian dies before publishing an exit. It never signals on a bare PID,
  a process group or an open path.
- `reconcile` reports storage errors in `writer_reservation_errors` and exits
  non-zero.
- A valid declaration of `stopped_early` or `blocked` makes an otherwise
  successful lane settle as `review_required`. The `lanes.settlement.*`
  settings (`config schema` lists each key, its values and default) decide
  which other signals hold a lane for review; `run --explain` shows each
  key's effective value and source.

## Steering

`provenant steer TARGET --brief TEXT` (or `--brief-file PATH`) durably queues
guidance for the exact running graph attempt. By default the attempt keeps
running and settlement delivers the text at its next turn boundary, resuming the
retained session when one is available. `domains.fabric.steer.delivery` sets the
host default (`queued` or `now`); `provenant steer --explain` shows the effective
mode and its source without steering. Pass `--now` to request the
session-preserving restart instead: once the text is durable and a route-bound
session identity is validated, custody requests a `Steered` stop and the graph
resumes that same session with the saved text. Without a retained session
`--now` refuses and leaves the attempt running; queued delivery has no such
gate. This is next-turn continuation, not live input injection. Status reports
operation and message IDs and successor state, never the steering text.
A steer for a lane on a peer is delivered through that peer; a peer on an older
release refuses it until upgraded ([fabric hosts](fabric-hosts.md)).
`chair message SESSION --text-stdin --channel CHANNEL` queues guidance as Fabric
mail for that session's own mailbox, read with
`provenant fabric mail read --session SESSION`. Per-adapter steering support is
`provider_controls` in `provenant help --all --json`. Replay and idempotency are
in the [Fabric spec](../specs/fabric.md#control-messages).

## Waiting

One blocking call covers mixed work; never poll or sleep in a loop:

```sh
provenant wait NAME/NODE NAME2 --any --pr 2721 --timeout 30m
provenant wait NAME --follow --timeout 1h --json
provenant wait --pr 2721 --until merged   # merge or close, whatever the head or checks
```

Targets are graph names, nodes or attempts; `--pr NUMBER` takes a pull request.
A pull request wait observes only and grants no merge authority (`provenant land`
merges). An expired wait exits 124 and leaves work running; a refused operation
exits 1. Sources are sampled, so intermediate states between samples are not
reported. Flags are in `provenant wait --help`.

## Tests and Git

Tests run Git only through `provenant_os::fixture` (`git_command()` or
`run_git(cwd, args)`), which drops the lane's `GIT_*` binding so a fixture never
commits into the lane's own repository (the workspace policy gate enforces it).
The [verifier](../../scripts/verify-nextest) also clears the calling lane's
`PROVENANT_GIT` executable override before tests; fixtures that need a selected
executable set it explicitly.
