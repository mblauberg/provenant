# Execution: runs

Owner: `crates/run`, `crates/records`, `crates/fabric-runtime`
Anchor: `crates/run/src/lib.rs`, `crates/records/src/stop.rs`

Run admits attempts and records their outcomes. [Launch](run-launch.md),
[settlement](run-settlement.md), [Git and delivery](run-git.md) and
[attribution](run-attribution.md) specify their boundaries. Paths are relative
to `tools/front-door/`.

## Operation IDs

The same operation ID and request digest replay the recorded outcome without
repeating effects; a different digest conflicts. A named graph replays matching
inputs and allocates a new name for different ones ([graph naming](run-launch.md#graph-naming)).
Each attempt has a unique work key, including its graph-assigned attempt number.
- Why: lost replies and concurrent requests must not duplicate work or identity.

## Unsupported launch fields

`UNSUPPORTED` covers refusing launch fields only: a declared write, network, resume or
skill-location gap, or a model gap with no eligible fallback. A degraded model, effort or
image-input gap is reported in the route diagnostics and the result, not as `UNSUPPORTED`.
Admission checks the adapter's row facts; an owner's capability overlay and gap policy apply
at routing and preparation, before the provider starts.
- Why: an error code must name a refused launch input, not a degraded control the launch can
  proceed without.

## Host Cargo home

Every lane uses the host-resolved `CARGO_HOME` (the host process's environment,
else `HOME/.cargo`). Adapters and the launching shell cannot replace it.
- Why: Cargo fingerprints dependency source paths, so a different home path defeats
  reuse even when symlinks reach the same content.

Lanes share the host's registry, Git databases and checkouts and may write them, so a build
fetches once for every later build. `domains.fabric.lanes.cargo_source_writes = false` makes them
read-only and Cargo offline; a missing dependency then fails offline, and the admission wrapper
names the setting, its source and the host fetch to run. A lane's own manual cargo invocation sees
the read-only Cargo home and `PROVENANT_CARGO_SOURCE_WRITES`. `credentials` and `credentials.toml`
are always denied read and write, including in relocated homes; host `config` files are read-only
data.

## Lane verification

Writer lanes run the checks and generators their change needs. The advisory
`[knobs] lanes.builds` policy is `targeted` by default; `allowed` permits wider
builds and `off` leaves builds and tests to the chair and CI. The project's
`verify.lane` port supplies commands, scopes and their source in the preamble
and launch receipt. Instructions in the brief override this generated guidance.
Git hooks remain part of commit and push.

## Publication order

Settlement imports and publishes private work before releasing writer custody; the
worktree lock stays held through both. A sealed terminal decision replays after
publication contention without relaunching the provider.
- Why: a second writer must not race unfinished publication.

## A writer stops on a token budget

Natural completion takes precedence over budget action. A warning does not stop work; a
hard boundary does. A provider without live usage exposes an advisory limit, never a
fabricated measurement. A token-budget stop commits dirty work safely. A wall deadline
and explicit cancellation never create a commit: settlement records the verified head,
commits ahead of the remote observation, dirty path count and push result in
`AttemptRecord.stop_work`, imports and publishes only commits already present, and leaves
dirty paths in the worktree. The host pushes the lane's own branch only when
`lanes.publish` is enabled and host transport is available; a failed push leaves the head
and unpushed count visible.

`status` and `result` report `budget_usage` beside the provider's totals: the unit
(`fresh_tokens`: uncached input, cache writes and output, excluding cache reads), the limit with
its source layer, and the fresh tokens counted. A missing figure is never a guessed zero.
- Why: a budget must preserve completed work, and one that excludes cache reads must not
  look unenforced beside a larger provider-reported input.

## Build strategy

The chair's host-owned warm check, `provenant verify` tiers and a landing Commands
gate dispatch build work through one runtime in `crates/run/src/build/`.
`build::run` is the only entry point and appends exactly one `JobOutcome` row per
job on every path. `build.*` leaves are typed when read: an unknown value warns
with the leaf and its source and falls back to the builtin value, so one bad leaf
never refuses a port table. There is one strategy, `slots`, declared by the
`BuildPort` in `crates/config/src/ports.rs`; lane strategies, wrapper layers and
command wrappers are removed. One host cap (`[admission.build].slots`) serves
every job. Lanes never enter this runtime.

Under `slots`, work runs in a host slot cloned from a bare store; layout and paths are in
[state](state.md#build-state-has-one-host-root). A slot holds one job at a time: custody
intent is written to `job.json` before spawn and the `intent.lock` lease is inherited by the
build's process tree, so a slot stays occupied until every child is gone. A working-tree
snapshot is a deterministic commit built from a copy of the lane's index; the lane's own
index, refs, worktree files and mtimes are never written. Nothing in a slot is copied back,
and a nonzero `slot_changes` count is reported on stderr. Stream output maps slot paths to
the worktree; no `--message-format` flag is injected. A slot job's `TMPDIR` is the short
alias to the slot's real `tmp` in the host cache, so a socket path under it fits `sun_path`;
only that env string uses the alias, and it is unlinked when a full reset frees `tmp`.
Unix socket path checks use the `sun_path` field offset in `sockaddr_un` to
derive capacity on each platform, reserving one byte for the terminating NUL.

The slot's Cargo target uses `build.target` (default `toolchain,worktree`).
`toolchain` is derived from the compiler selected by Cargo, including an
explicit `+toolchain` argument, so a warm cache built by another compiler
cannot be reused by a pinned build. `worktree` sets a checkout-specific
workspace-only rustc wrapper, giving workspace members separate fingerprints
while dependencies stay in the shared target. An empty key (`shared`) restores
the legacy shared target. `rustc -vV` release of
the last warm job is kept in `slot.json`; `check config` reports the configured
source layer and warns when that release differs from the repository's
`rust-toolchain.toml` pin.

A job runs locally, with its `exception` recorded and a warning, when it is sandboxed, not
eligible, offload is off, staging or the pool is unavailable or quarantined, or no snapshot
exists. A pool problem warns and runs locally; it never fails the chair's check.

Priority orders waiters and never preempts a running job. A free slot is taken at once;
only a busy pool writes a queue ticket whose liveness is its flock, so a killed waiter's
ticket is reaped by any other. Effective priority rises with wait (`build.queue_aging`), bounding
every level's wait.

Only an infrastructure failure inside 24 hours advances a slot's reset ladder (light reset, full
reset, quarantine); cancellation does not, and a clock rollback forces a full reset. Tick runs
hygiene and best-effort prewarm (`build maintain`) after collection; a scheduling failure warns
and never fails the tick.

`build report` derives its figures from `<state>/build/jobs.jsonl` (schema and field order:
`crates/run/src/build/ledger.rs`); an unknown row cannot pass. The host warm check,
`provenant verify` and a landing Commands gate each build one job through this runtime.

| Failure | Effect |
| --- | --- |
| admit killed mid-job | slot stays occupied until the lease frees; orphan group killed, then sync |
| store fetch or clone fails, store corrupt | `no_snapshot` or `pool_unavailable`, local with a warning; the store is recreated on the next fetch |
| checkout or clean fails | infra `git`, reset ladder, one retry before the first step |
| ENOSPC or EIO, or SEGV, BUS, ILL or ABRT in the child | infra `disk` or `crash_signal`, ladder |
| OS purges Caches | slot recreated with its record |
| ledger unwritable | row goes to the attempt scratch ledger and the report counts it missing |

- Why: the chair and landing share one strategy, one outcome row and one host cap.
- Owner: `crates/run/src/build/`, `src/admit.rs`, `src/verify.rs`, `src/pr/landing/gate.rs`

## Verification and admission

A writer preamble renders the project's `verify.lane` entries with their tier,
argv, scope and source. Invalid entries warn and are omitted; without a usable
entry the resolved `lanes.builds` guidance remains in force. The launch receipt records the same effective
valid entries and source as the writer preamble.

Admission attribution has host scope and serves the chair's host-owned warm
check. Before confinement each lane registers under
`<state>/admission/<class>/lanes/` for coordination; `admission::host_holders`
and `host_waiters` combine registered and standalone markers across projects.
Status and wait reasons name the holding project and lane. A stale registration
after a crash does not imply occupancy; a registration failure warns and the
host job proceeds. Registration grants no write to host state or other lanes'
records. Each lane's provider environment and pinned Provenant launcher carry
the resolved host build admission settings and state path, so provider-spawned
build commands can join the same cap with `provenant admit build --lock-only`.
- Why: the chair can widen what the integrated check covers, and one host cap
  bounds all compilation.

## Every limit names the layer that set it

`dispatch_profile` seals, for every effective knob not at its default, the layer that set it:
`launch` for a dispatch override, `host` for the host's `[knobs]` table or preset.
`provenant_config::knob_source` is the one reader, so status JSON and the preamble show the true layer.
- Why: a value reported under the wrong source sends the operator to the wrong place to change it.

## Provider config notices are warnings

A provider's own deprecation notice for inherited configuration (for example a deprecated
Codex `[features]` key) is a warning, not a failed turn. The adapter classifies it at the
decode site, never sets the stream's error flag, shows each distinct notice once per attempt
beside the applied route, and points at `providers.codex.clean_config`.
- Why: a stale inherited key must be actionable without reading as a provider failure.
- Owner: `crates/providers/src/codex.rs`, `crates/providers/src/stream.rs`,
  `crates/cli/src/run.rs`, `crates/cli/src/run/output.rs`

## Lane Git and import

Writers of one verified worktree incarnation share its files and hold occupancy together.
Each attempt has private Git state (HEAD, index, refs, objects, configuration, credentials)
in its attempt directory, so siblings never see each other's staging or unpublished commits
([custody](run-launch.md#admission-and-custody)). The host never executes with lane-mutable
Git configuration; confinement protects the repository's shared Git state.
Import uses Git's quarantined receive and verification, and publication compare-and-swaps the
host branch against the tip it observed. A lane whose history diverged from the branch is merged
by the host and published when the merge is clean and `lanes.history.rebase` is `allow` (the
default). When the branch still equals its custody-pinned launch tip, a lane rewrite moves it to
the lane head with a rewritten-history warning; the displaced tip is retained at
`refs/provenant/recovery/<oid>` in the same ref transaction. This does not depend on a push or a
remote-tracking ref. A host tip advanced during the lane takes the merge path regardless of those
refs. A real
conflict, unrelated histories, or `rebase = refuse` retains the lane's
private Git and names the cause and the setting; the host merge never runs a configured merge
driver, so a path a driver would merge conflicts when both sides changed it; a branch rewound behind the
pinned launch base is refused rather than fast-forwarded over, and is judged before the unrooted
tip. `lanes.history.unrooted_tip` judges the lane head before any merge runs, so a merge cannot
supply ancestry the head lacks; its `warn` and `off` values never override an unrelated-history
refusal. The base stays pinned until publication.

At launch, `--base` on an existing branch names that branch's merge target rather than an ancestry
requirement: the lane starts at the branch tip, and a branch behind its base warns
`BRANCH_BEHIND_BASE` with the number of commits behind while keeping its tip and the given base.
A branch that already contains its base launches without that warning. A base with no merge base
with the branch cannot be its merge target and refuses with `WRITER_SCOPE`, naming `--worktree` and
a merge or rebase remedy; a shallow clone whose missing history prevents proof warns and proceeds.
These rules apply both to a free managed path and to a clean checkout reused at an occupied path.

A worktree lock serialises publication (including file convergence) with each
uncommitted census. The census checks files against a temporary index seeded
from the branch tip. Each sibling can account for its own clean private commits
independently. A released reservation cannot erase a different writer's proof.

Before moving the branch, settlement takes Git’s own `index.lock` and merges
the two trees into a copy of the native index. Only a successful ref update can
install that copy. Disjoint host staging survives. A busy index, conflicting
staging or failed advance leaves the index alone and raises an advisory
`index_out_of_sync`. A no-op or resume never replays an index change. After an
interrupted publication, settlement reports a lock still present on resume.
It never removes a lock whose ownership it cannot prove. Locate the file
with `git rev-parse --git-path index.lock` in that worktree. Let an active
owner finish. Only once all writers have stopped and the lock is confirmed
stale, move the file aside. Inspect `git diff --cached` and run `git reset -q`
only if there is no staging to keep.
- Why: after a ref move, a stale index and an intentional staged undo can have
  identical contents.

Import retention refs belong to each attempt, even for an identical commit. Settlement clears
an attempt's import pins on every terminal outcome, and GC removes the pins of any settled or
missing attempt in one batched ref transaction. Cleanup keeps the import pin and import-extra
refs as recovery evidence while no writer slot is available or the fence listing has issues.
An unreadable run store leaves pins untouched: GC warns and carries on with its other passes.

A failed Git configuration read names its operation, the file when independent of a config
value, and a static key-class label, with a bounded diagnostic. Config keys, include paths,
values and stderr never enter errors, because values can contain credentials. A config-lock
collision from a sibling writer is waited out within one deadline shared by all attempts.

The GitHub credential receipt governs token delivery even when sandboxing is off: `none`
withholds host token variables, `injected` passes only the selected token, `ambient`
preserves the host environment and pins `GH_CONFIG_DIR` to the host's gh directory (as gh
resolves it) in the lane environment and `gh` shim, because an adapter may re-point the
lane's `XDG_CONFIG_HOME`. The receipt's `detail` names the directory and the setting that
chose it. A lane's pull requests follow `lanes.pr` (default `allowed`; the deliver template declares `pr_policy = "never"` for its writers): the provider's `gh` tool refuses PR writes
and mutating forge calls under `never`, forces drafts under `draft`, and only
forwards unchanged under `allowed`. The value and its source appear in the
preamble and launch receipt. `provenant pr open` needs a settled attempt and is
a host operation, not a lane one.
- Why: untrusted lane state must not alter shared Git or publish over another writer.

## Writer pin and re-pin

A graph pins its source commit at submission; a retry keeps that pin and the predecessor's
terminal head. Before any plan node spends tokens the host preflights the writer worktree.
`lanes.writer_dirty` names its effective value and layer: `wip_commit` (default) commits an
unheld tree's edits as a local WIP commit before launch, warns *WORKTREE_ADOPTED_DIRTY*
naming the commit and records it in the graph events; `refuse` stops at submission naming the
paths and the setting; `continue_in_place` keeps the edits and warns naming the retained
paths. A worktree another lane holds is always refused (boundary 2). The preflight covers
writer leaves in composites and loops. WIP mutation holds writer exclusion, refuses unsettled
reservations and rechecks head and dirty paths under it. Credential and Git-internal roots are
refused under every value. Launch and retry make one fresh `git status --porcelain`
observation of the checkout, excluding ignored paths; the typed DirtyWriter refusal names the
counted paths (the first few relative paths plus a count of the rest), display-sanitised and
bounded, while untrusted free-form reason text is never echoed into a diagnostic. A recorded
private attempt index is an earlier attempt's snapshot, not an observation of this checkout, so
it does not gate a new writer: it survives the stop and is checked only by removal and GC, which
would destroy it and its staged work.
- Why: a stopped lane's worktree committed clean by the operator, with only ignored output
  left, must accept a new writer, while a genuinely dirty tree still refuses.
- Owner: `crates/confinement/src/worktrees/custody.rs`

On a manual retry whose worktree head descends from the pinned commit, the retry re-pins to
that head and warns with both ids. A head that is not a descendant is refused, naming the pin
and the head and what to do.
- Why: a refusal the host could predict must not waste a plan node's tokens, and an opaque
  cause sends the operator to the wrong place.
- Owner: `crates/run/src/writer_dirty.rs`, `crates/run/src/writer.rs`,
  `src/fabric/graph_execution.rs`, `src/fabric/owner.rs`

A steer successor re-pins the same way: when the retained writer committed after its
predecessor was sealed, the successor adopts that descendant head, keeps the original
source pin and warns with both ids. Launch verifies the same writer tree and requires the
current head to descend from the sealed head; ownership origin alone does not block a
re-pin. A head that moved elsewhere is a typed continuation refusal, so the graph pauses for
retry instead of failing and the queued steering text stays recorded. A route without a
resumable session continues the lane through
`fresh_with_handoff` (the default), re-pinned from the same retained worktree.
- Why: an interrupt must not turn the lane's own commits into a failed graph, and the
  operator must not lose a queued instruction when the head advanced under its custody.
- Owner: `crates/run/src/holder.rs`, `crates/run/src/controls.rs`,
  `src/fabric/settlement.rs`

## PR contributions JSON reference

The [attribution contract](run-attribution.md) governs contribution records.
The [contribution owner](../../tools/front-door/crates/run/src/pr_contribution.rs)
and [command renderer](../../tools/front-door/src/pr/contributions.rs) define the payload.

## Stop intent

Supervisor owns one typed stop-intent protocol. `stop-intent.json` names the attempt scope,
reason, requester and operation ID; guardian, admission, import, publication and continuation
readers all use `read_stop_intent`. `cancel.json` is reserved for explicit cancellation and
cannot carry a steer. A valid explicit cancellation takes precedence over steering. A foreign,
malformed or unreadable intent grants no continuation or publication authority.

A delivered steer may preserve committed work while its authorised intent still matches. A
current explicit owner cancellation separately permits preservation under proven quiescent
custody, including after an earlier steer or natural exit, and vetoes continuation without
changing the provider's sealed stop cause. A replacement request invalidates an in-flight
preservation token. An attempt stop requested after a natural exit does not turn the finished
attempt into a cancellation. For graph stop, a Running attempt whose sealed provider exit makes
status report `settling` has a provider that can no longer act on a stop intent: when no holder
or settlement driver is live, the stop settles it as cancelled from the provider's own exit,
keeping that exit, the handoff and every captured artifact as evidence. The owner stop does not
prove delivery to the exited provider. Publication and crash replay retain that distinction.
A prelaunch explicit cancellation remains effective even when a never-spawned exit was sealed;
a wall deadline is not an explicit cancellation.
A live holder still gets the ordinary stop request and settles the attempt itself; an active
settlement driver or an already sealed terminal intent keeps ownership of it.
- Why: every stop reader needs the same meaning, and a steer must never cancel the work it
  intends to continue.
- Owner: `crates/supervisor/src/custody.rs`, `crates/run/src/settlement.rs`

## What follows a stop

Settlement classifies terminal outcome, sealed stop and graph node outcome together; no
settlement sent to the chair succeeds a graph node. Each cause declares its provider, host or
owner source once. Route-quality evidence uses provider-caused outcomes and work the
settlement declaration certifies; a host stop keeps its host source and is never quality
evidence. Missing account identity is unknown usage attribution, not a quality failure.
Each cause has one default next step and one per-node override point (`on_stop`); pinned causes
ignore overrides. A new route starts a fresh session. Unproved custody always goes to the
chair, and no successor writer starts while custody is uncertain. A restart preserves the
worktree and archives prior attempts. See [routing](routing.md) for route selection.
- Why: one decision keeps stop handling consistent and protects writer custody.

A writer's declared stop settles as `stopped_early`, or, when its final declaration is blocked,
as `blocked_environment` or `blocked_dependency` per its `blocked_on`, else `blocked` (an owner
decision, a missing capability or no kind given). Both take the `stopped_early` row unless the node
overrides it: a new route in a fresh session on the retained worktree. A junior route escalates to
senior; otherwise a declared route not yet launched is used, and an alias route may resolve again.

A lane's outcome is projected from its sealed settlement class and the verified delivery evidence.
No-work requires a known, unchanged head: the head must equal the launch pin, and the cause must be
`StoppedNoWork`. A `Moved` or `Unknown` head never produces no-work, so a lane that committed and
pushed before declaring `blocked` stays `blocked`. A verified pushed head with a moved input head
and a sealed `done` handoff closes the writer brief, even when a provisional failed settlement
reason was recorded (#4065). These facts are part of the terminal observation; no remote ref is
re-read during graph projection. Graph-owned overrides — a result warning, failed or not-attempted
delivery, and a configured deadline — apply above the projection, and the sealed stop agrees with
the projected cause.

The settlement-derived advance codes are `declared_stop` and `stopped_no_work`, owned by
`records::graph::GraphAttemptOutcome::advance_code`. Every other advance code comes from the owner or a
launch refusal. A real precondition failure on a successful-looking attempt is reported with its
settlement class as a named cause, never bare `other_failure`. Findings counts are not a writer
success criterion: a writer without a findings contract is not failed for absent findings.

With no different route, a stop that can continue on its own route (`stopped_early`,
`lane_token_lost`, `context_handoff`) takes the same route with a fresh session on the
retained worktree and branch, briefed with the previous handoff. That fallback is bounded by
`domains.fabric.graph.limits.continuations` (the restart and pause reasons name its value and
source) and by progress: after the first round each further round must add a commit or change
the handoff's `remaining[]`, else it pauses for the chair. A node `on_stop` entry wins over the
fallback. Any other stop with no route, or with the budget spent, pauses for the chair.

A `context_handoff` or `lane_token_lost` stop pauses the same way when the provider's exit made its
attempt `failed` or `timed_out`, because the sealed cause and the kept handoff still name the stop. A
`token_budget` or `blocked` stop whose exit did so does not pause: the graph cannot tell it from a
hard budget stop or a plain failure, so the node fails and the chair reads its reason and handoff.

A lane refused for authentication before doing any work (no non-synthetic assistant turn, tool
activity, non-zero token usage, or writer work) settles as `lane_token_refused` rather than
`lane_token_lost`. It re-reads the account's current token and starts once more with the same
configuration in a fresh session (whether the lane is a reader or a writer, pinned or not),
reusing the node's declared routes, alias, agent name and account selector without excluding the
refused model (an alias draw may pick another pool member). A writer reruns its original brief
without a synthetic handoff only when settlement has positive evidence of no work (no stream work,
no declaration, a completed uncommitted-files check that found nothing, and Git evidence that the
head is unchanged). If any of those facts is missing, unreadable or unknown, or shows writer work
(uncommitted edits, moved head, handoff, or declaration), the stop upgrades to `lane_token_lost`
with its mid-run reason so the existing handoff path applies and the original brief is never rerun
over existing work. One retry is the ceiling whatever `on_stop` says; a second refusal settles once
for the chair with a reason saying the token was refused at start, never retrying in a loop. A
token lost after work began keeps `lane_token_lost` and its handoff path. Refresh tokens never
enter the sandbox.

A provider error that carries no kind and no status is split by what it says before it settles as
`unclassified`. Wording of a dropped connection (a reset, a closed socket, a failed lookup; the
markers live in `crates/core/src/retry.rs`, the one owner of transient text) settles as
`provider_transport`: the provider's own, transient, one fresh same-route attempt on the retained
worktree, then a new route. Wording of a lasting provider-local store fault (a full or failing disk,
a damaged database; the markers live beside the OpenCode decoder) settles as `provider_store_failed`:
a host cause, never retried on the route, so a full disk is not repeated in a loop; it goes to the
chair. A message naming both a store fault and a dropped connection is the store fault. Contention
(`database is locked`) and a bare `Failed to execute statement`, which names no lasting fault, stay
`unclassified` and keep its single retry. Neither typed cause resumes the dropped provider
session: a graph restart is always a fresh session (#4221). A quota or authentication refusal in
the same stream settles as that refusal, never as either. Whatever a node overrides or has left
to retry, a stop whose custody is not proved released never starts another writer.

A `blocked` stop is pinned to the chair, and its pause says which kind: only `owner_decision`
and `capability` read as such, and a handoff with no `blocked_on` says the kind was not given.
`blocked_environment` retries once on the same route in a fresh session, then pauses for the
chair as an environment problem; `blocked_dependency` pauses as a wait. Neither is pinned.
- Why: the chair must see whether a restart resumes committed work, and a writer that stops
  early on its only route should continue, not wait for a manual relaunch.
- Owner: `crates/records/src/stop.rs` (`STOP_TABLE`), `crates/fabric-runtime/src/graph/transitions.rs`,
  `crates/fabric-runtime/src/graph/next_step.rs`; the adapter split of an unkinded error is
  `crates/providers/src/opencode.rs` (`unknown_error`)

| Cause | Default | Pinned | Retries |
| --- | --- | --- | --- |
| `stopped_early` | `new_route` | no | 0 |
| `stopped_no_work` | `new_route` | no | 0 |
| `blocked` | `chair` | yes | 0 |
| `blocked_environment` | `chair` | no | 1 |
| `blocked_dependency` | `chair` | no | 0 |
| `handoff_missing` | `chair` | no | 0 |
| `handoff_malformed` | `chair` | no | 0 |
| `empty_result` | `new_route` | no | 1 |
| `uncommitted` | `chair` | no | 0 |
| `input_required` | `chair` | yes | 0 |
| `context_handoff` | `new_route` | no | 0 |
| `token_budget` | `chair` | no | 0 |
| `deadline` | `chair` | no | 0 |
| `cancelled` | `chair` | yes | 0 |
| `provider_stop` | `new_route` | no | 1 |
| `process_crash` | `new_route` | no | 1 |
| `auth_required` | `new_route` | no | 0 |
| `usage_limited` | `new_route` | no | 0 |
| `model_unavailable` | `new_route` | no | 0 |
| `adapter_unavailable` | `new_route` | no | 0 |
| `permission_denied` | `chair` | no | 0 |
| `identity_mismatch` | `chair` | yes | 0 |
| `lane_token_lost` | `new_route` | no | 0 |
| `lane_token_refused` | `chair` | no | 1 |
| `source_view_refused` | `chair` | no | 0 |
| `route_refused` | `chair` | no | 0 |
| `access_policy_refused` | `chair` | no | 0 |
| `disk_floor` | `chair` | no | 0 |
| `disk_unobserved` | `new_route` | no | 1 |
| `prompt_unreadable` | `chair` | no | 0 |
| `cloud_placement_removed` | `chair` | no | 0 |
| `write_grants_refused` | `chair` | no | 0 |
| `worktree_busy` | `chair` | no | 0 |
| `launch_handoff_refused` | `chair` | no | 0 |
| `preparation_refused` | `chair` | no | 0 |
| `retained_writer_import` | `chair` | no | 0 |
| `unsupported_platform` | `chair` | no | 0 |
| `unknown_pacing_account` | `chair` | no | 0 |
| `unregistered_account` | `chair` | no | 0 |
| `credential_helper_failed` | `chair` | no | 0 |
| `command_unavailable` | `chair` | no | 0 |
| `host_native_unconfigured` | `chair` | no | 0 |
| `spawn_failure` | `new_route` | no | 1 |
| `settlement_failed` | `chair` | no | 0 |
| `lost` | `chair` | no | 0 |
| `unsettled` | `chair` | no | 0 |
| `quarantined` | `chair` | no | 0 |
| `steered` | `chair` | yes | 0 |
| `unclassified` | `new_route` | no | 1 |
| `provider_transport` | `new_route` | no | 1 |
| `provider_store_failed` | `chair` | no | 0 |

`model_unavailable` is a route-level depletion, not an adapter failure. The
typed outcome is preserved through settlement, and the stop moves to the next
eligible candidate in the same tier as `usage_limited` does, with the rung,
target and tier of the hand-off recorded on the restart. An exact model pinned
without a pool still has a tier: the first tier in `depletion.tiers` whose pool
serves the stopped model's family stands in, so a capacity stop can hand off.
Only a pinned exact model with no fallback allowed refuses. A pinned-route
refusal names cause-neutral options: another eligible entry in `node.routes`,
an applicable depletion ladder configured through `depletion.rungs` and
`depletion.tiers`, or removing the route's account/model pin. The per-cause
`on_stop` setting does not add a fallback when the cause already defaults to
`new_route`.
