# Disk use and garbage collection
Owner: provenant
Anchor: tools/front-door/src/tick.rs

Procedure for `provenant disk report` and `provenant gc`. The rules are in the
[disk spec](../specs/disk.md) and [state spec](../specs/state.md#retention-keeps-evidence).
Keys, defaults and their sources are in `provenant config schema --all`
(`gc.*`, `retention.*`, `lanes.cargo_cache_max`) and `provenant config show --full`.
A lane cache that holds only its ownership marker and `CACHEDIR.TAG` is
reclaimed in one pass; lane launches no longer create one.

## Inspect, preview, apply

```sh
provenant --project /absolute/path/to/repo disk report --json   # read-only; check data.errors first
provenant --project /absolute/path/to/repo gc --dry-run --json  # preview everything
provenant --project /absolute/path/to/repo gc --apply --json
```

- A report with errors is a partial census; do not rely on its totals.
- A preview never authorises deletion: apply refreshes custody and census
  evidence, and skips busy items for a later pass. Read the JSON for per-item
  outcomes.
- `gc --idle DURATION` overrides `gc.idle` for one run; `--idle 0` makes
  ownerless idle artefacts eligible at once. `--full` lists each affected PID
  where the text output aggregates them.
- Attempt scratch is collected before the other classes, in at most half of an
  applied pass while they wait, and each side resumes where it stopped. A settled attempt
  whose scratch exceeds `gc.attempt_scratch_max` (default `2G`, `0` disables it)
  is collected without waiting out `gc.idle`; the effective value and source
  appear as `attempt scratch cap` in text and `attempt_scratch_max_bytes`/
  `attempt_scratch_max_source` in JSON. An unmeasurable tree stays.
- A writer's scratch follows `gc.idle` once the host branch contains its work.
  If its import was refused, cancelled or never finished, or it left staged
  changes, its private Git is kept at any age, including by the reconcile that follows
  settlement; `provenant reconcile LANE` retries an unfinished import.
- Any other settled attempt whose record is unreadable or cannot prove custody is kept
  only for `gc.scratch_grace` (default `1d`, source shown by `provenant gc`),
  measured from the scratch tree's newest write. Fresh locks and no live
  continuation still gate collection; settlement releases the same scratch.
- A read-only preview spends at most `gc.preview_budget` (default `1s`) on each
  run-store class (attempt scratch, provider state, payload cap), then moves on;
  `gc.sweep_budget`, capped by `--timeout`, bounds the whole pass. A budget
  stop exits 0 with `partial` set and a `GC_BUDGET_STOP` warning that names
  the bound, its value and source, and whether to raise it or use `--apply`.
  A preview saves no cursor, so a rerun starts from the beginning. The line
  `git worktrees: N of M not reached` (`worktrees_not_reached` in JSON) means the
  pass ran out of time; a repository with hundreds of worktrees can need a longer
  `gc.sweep_budget`. Attempt
  scratch is collected largest first within each resume page, and the report
  lists reclaimed bytes per retention class.
- The advisory stale-graph scan, dweller census and stranded-work survey run after collection under
  the same deadline, and the census caches one observation per pass, so a large
  settled store cannot outlive `--timeout` or spend `gc.sweep_budget` before
  anything is collected. The report names how many settled candidates were
  decided, collected and deferred with their bytes when measured; retained
  bytes are unknown when not measured. Previews say what would be collected,
  and a class not reached is unmeasured. A preview lists every attempt whose
  scratch an apply would free or trim, even when its tree could not be measured
  in the preview's walk budget: its bytes show as unknown (`null` in JSON), never
  zero, and the pass total is then unknown. An undecided candidate is kept.

## Kept writer scratch

A writer's private Git (`<state>/attempt-scratch/<attempt>/tmp/<candidate>/git-common`
for refs and the index, `git-objects` for objects) is kept at any age while it may
hold work the host repository lacks: an object in the view's own store the host
does not have (a commit on a side branch, a tag, a stash entry, a detached HEAD, a
dropped commit no ref names, a packed object), staged paths in an index, an unfinished
Git operation or a leftover `index.lock`, or a split index. Only that Git is kept: the
rest of `tmp`, which is almost all of it, is freed, and what remains is a few megabytes
per attempt. All of `tmp` is kept when settlement refused or never finished the import,
or recorded staged paths or an unfinished merge (the files named below). A view that
could not be read is also kept whole, and tried again. Scratch whose attempt directory
is gone, or whose request this release cannot read, is kept whole and reported; remove
it by hand once you know that nothing in it is needed. Once reconcile decides a view is kept for a person it drops
the attempt's retained marker, so the attempt leaves later `provenant gc` reports.
Find it by the private Git still on disk: a finished writer that is still listed
well after `gc.idle` was kept.

Anything else a lane left in `tmp` goes in a trim as well as in a full free, including
uncommitted files in a second worktree or a clone it made there. Commit or copy such
work out of `tmp` before the attempt settles.

A `tmp.free` beside `tmp`, or alone, is a freed view whose deletion stopped. It holds
no kept work and needs no recovery. Alone, the next pass finishes it at any age; beside a
`tmp`, it waits for that `tmp`, as does an attempt still continuing or settling.

```sh
S=<state>
find "$S/attempt-scratch" -mindepth 2 -maxdepth 2 -type d -name tmp | while read -r tmp; do
  attempt=$(basename "$(dirname "$tmp")")
  [ -e "$S/attempts/$attempt/writer-objects.json" ] && echo "$attempt"
done
```

`retained-index.json`, `private-merge-retained.json` or `object-import-refused.json`
in `<state>/attempts/<attempt>` names the cause when settlement recorded one. A stash
or side branch has no such record, so look at the view itself.

An unreadable view (a Git timeout, an unmounted repository) keeps its marker and is
tried again by the next pass; fix the cause and let it run.

To release kept scratch, copy the private Git somewhere durable first. The copy holds
everything the view had, including older stash entries, a detached HEAD, conflicted
paths and an open merge or rebase, and it is usually a few megabytes:

```sh
V=<state>/attempt-scratch/<attempt>/tmp/<candidate>
KEPT=<durable-directory>/<attempt>
mkdir -p "$KEPT" && cp -Rp "$V/git-common" "$V/git-objects" "$KEPT/"
diff -r "$V/git-common" "$KEPT/git-common" && diff -r "$V/git-objects" "$KEPT/git-objects" && echo identical
```

Only after `identical`, remove that one attempt's `tmp` directory
(`<state>/attempt-scratch/<attempt>/tmp`); change nothing else under the state root.
There is no command for this: `provenant gc` never removes work the host lacks. The
copy reads the host repository's objects through `git-objects/info/alternates`, so it
needs that repository to stay where it is, and objects no host ref reaches can be
pruned there: recover the work soon.

Point the copy's common directory at the copied objects, look at the work, and fetch
what you want to keep into the host by object ID. `$KEPT` must be an absolute path. A
newer view already has this pointer, but it names the original `git-objects`; rewriting
it works for every view and removes nothing from the copy:

```sh
mkdir -p "$KEPT/git-common/objects/info"
printf '%s\n' "$KEPT/git-objects" > "$KEPT/git-common/objects/info/alternates"
K=$KEPT/git-common
git --git-dir="$K" for-each-ref                      # branches, tags, newest stash
git --git-dir="$K" stash list --format='%gd %H'      # every stash entry
cat "$K/HEAD" "$K"/worktrees/*/HEAD                  # a detached HEAD names a commit
git --git-dir="$K" diff --cached --name-status HEAD  # staged paths in the common index
for i in "$K"/worktrees/*/index; do GIT_INDEX_FILE=$i git --git-dir="$K" diff-index --cached --name-status HEAD; done  # the registration's own index, when it has one
git -C <host-checkout> fetch "$K" <object-id>:refs/rescued/<name>
```

Staged paths, conflicts and an open merge or rebase live only in the copy. Keep it until
that work is finished or known to be superseded.

## What is removed and when

`RETENTION_CLASSES` in `crates/config/src/gc.rs` declares each class, its
trigger and its settings. Full GC runs every class; pressure collection (free
space below `gc.free_floor`) runs only classes that declare the pressure
trigger; `provenant tick` takes the same path.

- Preview reads local refs only, with no forge reads. Failed forge reads fall
  back to last-fetched refs and never imply an absent PR.
- A class the pass did not reach reports `not run in this pass`; a measurement
  stopped by `gc.sweep_budget` is `partial` and resumes next pass. Neither is a
  measured zero. `known bytes` in the apply summary is a lower bound, because
  classes without a measurement are not counted.
- A paused or pending graph older than `gc.stale_graph_age` whose branch has
  merged or whose PR is closed warns with its age and evidence. `gc --apply`
  stops it through the path `provenant stop` uses.
- A settled graph journal is collected after
  `domains.fabric.graph.retention_days` (default 3). Before deleting its
  checkpoint or derived files, GC checks the run store for active and
  custody-pending attempts for that project and graph. A matching attempt
  keeps the graph, including an unreadable checkpoint and files resumed from a
  partial cleanup. If the run store cannot prove a graph's references, GC
  stops without deleting that graph's files. Archive directories left under
  `retired/` by older releases are collected at the same age only when their
  graph references can be checked. Peer-hosted graphs retain an origin
  reference on another host. The current peer protocol has no durable origin
  release receipt, so GC keeps graphs with a peer-origin binding, including
  unreadable checkpoints, orphan sidecars and archived files. The `peer-`
  graph-name prefix used for peer graphs preserves that protection if
  interrupted cleanup removed the binding sidecar. These graphs remain until
  the protocol can prove origin release.
- After a merge, background cleanup removes only that branch's worktree and
  attempt scratch. At lane launch and at settlement, free space on the state
  volume below `gc.free_floor` starts one bounded best-effort sweep; no daemon
  is required. The effective floor and its source are printed by `provenant gc`
  (`free-space floor` in text, `free_floor_bytes`/`free_floor_source` in JSON).
  Below `gc.critical_free`, work warns and continues unless `policy.DISK_FLOOR`
  is `refuse` (see the
  [disk spec](../specs/disk.md#dispatch-and-new-build-pressure)).
- `provenant gc --free-floor SIZE` waits for a sweep already holding the lease
  for up to `gc.sweep_budget` and then collects on the freed lock with the
  remaining budget. It never reports an empty skip as success; if the bound
  expires it fails and says so.
- The report's `uncollected` rows (text: `uncollected ...`) name what stayed,
  its bytes (or that bytes are unknown), and why: live holder, uncertain
  custody, retained evidence, unmerged work and similar. `gc --json` and
  `gc --full` show one row per candidate; the default text view aggregates
  them by class and reason.
- Cargo targets are measured in private bytes (blocks no other clone shares),
  and eviction drops the least recently used first. `gc --dry-run` names each target it
  would remove with its worktree, reason (`worktree gone`, `worktree replaced`,
  `idle`, `over budget`, `tombstone`) and the evidence that dated its last use
  (`last-use stamp` or `file times`). Live custody and held Cargo locks always
  protect a target. Custody and budget rules are in the
  [disk spec](../specs/disk.md#scratch-and-cache-custody).
- Registry and Git downloads live in the host `CARGO_HOME`, which Cargo owns.
  Lanes write to them by default; with `domains.fabric.lanes.cargo_source_writes` set to `false`
  a missing dependency needs a host fetch.

### Project bindings

- A registered project whose common directory is gone protects nothing. Launch
  confinement, tick settlement and forge polling skip its binding. A registered
  project whose verified primary checkout has vanished while its common
  directory survives is skipped by settlement and forge polling, which warn
  once with `PROJECT_ROOT_VANISHED` and the `provenant gc --apply` unregister
  command instead of failing every tick. GC retires either binding once its
  record has been idle for `gc.idle` (or the `--idle` override), including a
  vanished temporary checkout whose separate Git common directory survives;
  `gc --dry-run` names the bindings it would retire. The private host-project
  directory stays, so a checkout that returns reuses its ports and settings.
- A registered project that still exists but whose layout cannot be read warns
  at launch and protects that project's whole root instead of refusing an
  unrelated launch.

### Worktrees and branches

- The scheduled sweep removes only worktrees and branches that Provenant made,
  judged by the record Provenant wrote when it made them, never by path or name.
  It lists the others with their size and leaves them.
- Two kinds of worktree can go before their work is delivered: one made with
  `provenant worktree create` that no lane used, and a lane's own that has gone
  idle. The branch then stays; only landing removes a branch. Work already in the
  fetched default branch counts as landed.
- A worktree that Provenant made is kept while anything in it is newer than
  `gc.idle`, its branch has an open pull request, or GC cannot tell.
  `--idle 0` skips only the first of these.
- `provenant gc --apply`, run by hand, also collects foreign worktrees and local
  branches. Its first pass previews and records that preview for the repository.
  Opt out with `gc.projects.{project}.foreign_worktrees` set to `keep`.
- `keep_paths` and `integration_branches` take path and ref patterns. A kept path
  also keeps every directory above it, so a pattern that matches a file in a
  checkout, tracked or not, keeps the whole checkout.
- Removal needs clean working data and a head retained in a Git store that
  survives deletion. Unknown custody, run, forge or census evidence keeps the
  item. GC keeps a checkout with initialised submodules; remove it with
  `provenant worktree remove`, which checks them recursively.
- `<state>/gc/removed.jsonl` lists everything an applied pass removed, with the
  reason and, for a worktree or ref, the commit to recover it from.
- `Git lock has no live holder` names a locked worktree whose owner seems to have
  gone. GC leaves it. Check that nobody needs it, then run the
  `git worktree unlock` command in the message; the next pass treats it like any
  other worktree.
- Undeclared ignored files, such as local databases, keep a worktree. Declare
  regenerable and keep paths before collecting output, and record a ref's
  reported head before recreating it.
- Remote pruning acts on pushed or held refs (`remote_branches = 'managed'`
  by default; `never` disables it). Each deletion rechecks open PR heads and
  bases and leases the push on the observed tip.
- Explicit discard first publishes a private archive (retention
  `gc.discard_archive_retention`); if the source changes during archiving or a
  path cannot be represented, the worktree stays. Clean subsumed removals need
  no archive.
- A process denied observation (EPERM) yields one aggregated warning, not a
  block, when no observed path is beneath a candidate and its credentials could
  own that candidate; other users' and system processes are not reported.
  Incomplete descriptor evidence still protects the candidate.

### Scheduling

On macOS the tick agent schedules collection; other installs schedule
`provenant tick`. The daily sweep runs whatever the free space. If another tick is running, the invocation reports `tick=busy`
and exits immediately. A failed or interrupted sweep retries after 15 minutes, then
1, 4 and 16 hours (capped at the daily cadence); tick shows `gc=retry_pending`
with the failure's age and next retry. A sweep that stopped at its budget ends
as `partial` and counts as progress. Read the tick logs when a sweep fails.

Port command receipts and graph checkpoints have their own classes. A
collected graph name stays reserved so its identity is never reused. A graph
past its retention age is collected even when its checkpoint is unreadable; an
unreadable receipt is reported and kept. An undecodable attempt record is likewise preserved under
`quarantine/`; once supervisor evidence proves its owner quiescent, reconcile reclaims the writer
lease with a typed warning naming the source, and neither collection nor release deletes the
record. Completed exit evidence can prove same-boot quiescence; an exit still settling keeps the
fence. For uncertain
custody see [worktrees](../worktrees.md) and [lane recovery](lane-lifecycle.md#recovery).

## Detached services and unsettled lanes

Provider executables do not inherit the guardian's writer, custody or port
leases, and an open resource path alone never authorises killing a service.

If cleanup reaches its stop deadline, warnings name an observable PID, short
command and writer-lock resource, or say the holder is unknown. Close an
identified service through its own controls, or wait for it to exit, then run
`provenant reconcile NAME/NODE#N`. Descriptor discovery is bounded and may be
incomplete. An unresolved reservation is a custody fence: never unlink
`writer.lock` or delete the worktree to bypass it. Guardian loss keeps the fence
even when no process holds the kernel lock.
