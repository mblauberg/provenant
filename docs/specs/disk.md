# Disk report

Owner: `crates/os/src/disk.rs` (measurement), `crates/confinement/src/disk.rs`
(lane classes), `crates/confinement/src/worktrees/census.rs` (EPERM census),
`crates/run/src/disk.rs` (run inventory), `src/disk.rs`
(composition), `src/gc_sweep.rs` (sweep custody),
`crates/run/src/build_dir_gc.rs` (Cargo targets),
`crates/run/src/retention.rs` (scratch)
Anchor: `crates/os/src/disk.rs`, `crates/run/src/disk.rs`, `src/gc_sweep.rs`

`provenant disk report` inventories leftover lane caches, worktrees and the host state
root; `DiskReport` documents the fields and the [disk and GC runbook](../runbooks/gc.md)
the procedure. Paths are relative to `tools/front-door/`.

The state root also holds `warnings.sqlite3`, one STRICT `seen` table that remembers
per-change warning keys (code, first and last seen time, count). Rows older than the
host setting `warnings.dedup_retention_days` (default 30 days, shown with its source in
`provenant config schema --all`, or with `provenant config show`) are pruned on each write. The retired `config-warning-*`
and `root-warning-*` marker files are deleted by the `retire-warning-markers` install
migration; nothing else in the state root is touched.
- Why: dedup memory is bounded and survives a restart, without leaving a marker per
  finding in the state root.

## Strictly read-only

The report creates, deletes, repairs or settles nothing; SQLite may touch only an
existing store's `-wal` and `-shm` companions. An unreadable run store falls back
to a filesystem-only inventory with an error.
- Why: inspecting disk use must be safe while lanes run.

## Bounded walks that never follow links

The walk never follows symlinks or crosses a device boundary, and each measured
path has an entry, time and depth budget; reaching one records an error and keeps
the bytes measured so far. Hard links count once.
- Why: a link or a huge tree must not send the report outside its roots or hang it.

## Figures are observations, not promises

No figure promises bytes recoverable by deletion, a fallback measurement says so,
and the report is a sequence of observations, not a snapshot.
- Why: users decide deletions from these numbers.

## Classes grant no authority

Lane classes reuse GC's owner and reason policy. Missing or ambiguous writer
evidence stays unknown and protects its cache. A `reclaim` hint never becomes
deletion authority: GC revalidates its own conditions.
- Why: a report row must never become deletion authority.

## Scratch and cache custody

Released read-only attempt scratch becomes collectable after `gc.idle`, with no
branch, PR, graph or worktree condition. Settled writer scratch (`tmp/`) does too
once the attempt is terminal with its effects complete and no live holder,
writer slot, live settlement owner or Cargo lock holds the files, and sooner when
its branch is merged, its PR closed, its graph cancelled or superseded or its
worktree removed. A settlement driver keeps the attempt's private Git objects and
review source checkout busy until its import and final reconciliation finish;
GC holds the same lease throughout collection and retains scratch until settlement is
complete, including between retries or when ownership cannot be determined. Existing
custody failures remain reported when they prevent collection. Live, busy and
unreleased attempts are never touched, and collection preserves durable results,
handoffs, logs and process records. After a merge, cleanup targets only
the merged branch's worktree and attempt scratch.

Three size caps bound the classes that grow without a retention age.
`lanes.cargo_cache_max` budgets the lane Cargo cache, `retention.payload_cap_bytes`
budgets bulk payload across attempt directories, and `gc.attempt_scratch_max`
(an overridable default whose value and source appear in GC output) caps one
attempt's scratch. `0` disables the scratch cap. An attempt whose scratch is
measured over that cap becomes collectible once settled, without waiting out
`gc.idle`. A partial measurement is a lower bound: it proves a tree over the cap
and never one under it. Live, continuing and unsettled
attempts are never collected by a cap.
- Why: a single large settled attempt must not hold the volume hostage until
  its idle age passes, while uncertain measurement must never authorise removal.

The sealed settlement disposition decides whether a writer's private Git is still
needed. `WRITER_SETTLED` is sealed only once the host branch contains the lane's
verified head, settlement must also have completed, and no retained-index or
private-merge marker may exist. The binding that names the private view is
permanent, and the import receipt also completes for a writer cancelled before its
import or whose worktree was removed, so neither proves anything. Any other
launched writer's `tmp` is kept whole, at any age, cap or grace, and the report
names why. The same holds when the attempt directory that would prove it is
missing, or holds a request this release cannot read.

A lane's `tmp` is temporary by contract: its work belongs in its worktree or in Git.

The invariant is that deleting scratch never deletes a Git object the host lacks.
Such an object can live only in the view's own object store, so a settled writer's
`tmp` is freed one of two ways, decided by one proof taken under the locks the
removal holds:

- Free all of `tmp` when the host holds everything in the view. The view's
  identities match the sealed binding and no Git operation is open (a leftover
  `index.lock` counts as one). Every object in the view's own store, loose by name
  and packed from each pack's index, is in the host's store; the view's alternates
  are never read, and a pack without an index counts as not held. `git-common/objects`
  holds nothing, or only the pointer to the view's store that preparation writes,
  byte for byte; anything else there counts as not held. Each index equals
  the settled head's tree and none is split. The view has no registration but the
  lane's own. The host borrows no objects from the run store, directly or through
  nested alternates; alternates that cannot be followed safely (a quoted path, more
  than 8 levels, more than 64 stores, a file over 1 MiB) count as borrowing. The
  free renames `tmp` to `tmp.free` in the same scratch root without replacing
  anything, syncs the directory, then deletes it. The rename is the commit point:
  before it the view is whole and is proved again, after it there is no view, only a
  remainder. Scheduled GC finishes a remainder on its own at any age and under any
  scratch cap; beside a `tmp` it waits for that `tmp`, and the removal finishes it
  first. An attempt that is continuing or whose settlement effects are not done waits
  as usual, as does a view kept whole, with its remainder. Reconcile finishes either
  as it removes. The retained marker and the scratch root go only once it is gone. A
  remainder that cannot be deleted is reported and keeps `tmp` and the marker. A
  preview writes nothing and counts the bytes it can measure. Whatever a lane leaves under `tmp.free`
  is temporary by contract, and never changes how `tmp` is judged.
- Otherwise trim: free everything in `tmp` except the bound candidate's
  `git-common` and `git-objects`, in place, so the sealed paths stay valid. The
  retained marker is dropped only once the trim is complete, and an interrupted trim
  is repeated by the next pass. A kept private Git has no age limit and no other
  release: it costs a few megabytes per view (about 4 MB measured), while the build
  output beside it, which is almost all of `tmp`, is gone. A view that is readable
  but not provably held is trimmed too: one with another registration, more than
  1,000,000 objects, an index or a pack index over 64 MiB, or a host whose alternates
  cannot be followed as above.

A view that cannot be read is kept whole and tried again: a missing or swapped part,
a missing host repository or index, a Git call that times out, a spent pass or
preview budget, or a cancelled pass. The same keep applies to everything settlement
has not finished with, and for a writer whose worktree lies inside its own `tmp`,
which no launch mode does. No ref, stash, reflog or reachability rule is needed: each is
only a name for an object, and the store is what a removal deletes.

The host is the primary checkout sealed at launch (the sealed request's project only
when there is none, since that can be a lane worktree pruned after its merge), never
the view's alternates. The proof costs one `git cat-file --batch-check`, one
`git show-index` per pack and one `git diff-index` per index. All run in the
host, and `diff-index` reads a copy of the index kept outside the attempt, so a
preview writes nothing to the attempt and reports the bytes a trim would free. Every Git call shares the caller's
cancellation and what is left of its pass or preview budget, up to 10 seconds per
view.
- Rejected: reachability from a host ref, because a squash merge deletes the branch
  and so would keep almost every finished writer; existence in the host store is the
  rule, and scratch is not a backup of what the host later prunes. `WRITER_SETTLED`
  is sealed only once the host branch contains the head, so losing that head later
  needs someone to delete the branch in the host and Git to prune it. Keeping the
  private Git for every such head would grow without limit in a repository that
  squash-merges. Deciding by the
  refs, stashes and reflogs in the view, which name work but are not the work: any
  unnamed or packed object escaped them. Keeping all of `tmp` for a view with work
  the host lacks, which held about 2.5 GB of build output for 138 MB of Git.
- Why: reading the binding as unimported work kept every finished writer's
  scratch, while a grace that ignored the disposition could delete real commits.

Any other settled attempt whose run record cannot be read or cannot prove custody is
not kept forever. `gc.scratch_grace` (default `1d`, overridable, with its source
reported by `provenant gc`) bounds how long such scratch is retained. The grace
runs from the newest observed write in the scratch tree and its private-Git
marker, so a live writer restarts it; when the grace has passed, collection
still needs free publication and writer locks and no continuation. Settlement
uses the same grace release, so an attempt that never produced a custody proof
is reclaimed at settlement or by the next sweep. A recent marker or one recent
write decides it without a full walk; otherwise a tree that was not wholly
observed is kept and reported with the reason.
- Why: a crashed attempt with a missing receipt or an unreadable record would
  otherwise keep gigabytes of scratch on a full host indefinitely.

Projects may declare shared build cache paths for lanes. A warm slot target
is keyed by `build.target` (default `toolchain,worktree`): `toolchain` uses the
compiler selected by Cargo, including a `+toolchain` argument, and `worktree`
sets Cargo's workspace-only rustc wrapper to a checkout-specific executable
path. Workspace-member artifacts stay isolated while dependency artifacts
remain in the shared toolchain target. Discard archives
exclude ignored build output (`target/` and
any `CACHEDIR.TAG` directory) and expire after `gc.discard_archive_retention`.
In shared targets, unlocked `debug/incremental/*` sessions older than `gc.idle`
are trimmed; held or unprobeable locks report busy and are spared.

`lanes.cargo_cache_max` budgets shared Cargo targets; its effective value and
source are observable. Explicit GC and disk-floor collection reclaim eligible
targets least recently used first. Full GC also removes, within or beyond the budget and
whoever made the worktree, a managed target whose worktree is gone or replaced
and one unused for `gc.cargo_target_idle`. Lane launches no longer create
private Cargo caches; a leftover directory holding only its ownership marker and
`CACHEDIR.TAG` is reclaimed in one pass whatever its owning project. One owner
classification (live, foreign, replaced, gone) serves the leftover lane caches
and shared targets.
Last use is the newer of the recorded stamp and the newest file time,
and every removal names its target, owning worktree, reason and dating
evidence. Each removal rechecks last use under the Cargo locks immediately before
detaching anything (newest file time, stamps and the cache root's activity
marker); newer use keeps it for a later pass. Cargo locks and live attempt
custody protect targets whatever their size or age, a failed lock probe keeps
the target with its cause, and recent writes stay protected. A managed target
is renamed to a tombstone under its held
locks before deletion, so an interrupted pass never leaves a partial target
where Cargo builds. A preview names exactly what apply removes from the same
state. Measurement stops only at the sweep deadline, preview included; a
stopped census reports partial measurements and resumes. Nothing depends on
`CACHEDIR.TAG`.
- Why: worktrees removed without a lane settlement, and chair or hand-made
  worktrees, would otherwise keep their targets forever while the cache stays
  under budget.

`provenant gc` reports a Cargo target's reclaimable bytes as private bytes (the
blocks no other clone shares) where the filesystem can report them. Where
private bytes are unavailable the report says so, reports allocated bytes and
never zero, and names which figure it carries; the budget arithmetic and
per-target totals use that same figure.
The budget compares the sum with the configured byte cap, not volume occupancy,
and eviction stays oldest-use-first rather than ranking by bytes freed.
- Why: allocated bytes are not the space a deletion recovers, and a zero
  fallback would mislead the same decision.

An EPERM process with complete descriptor evidence and no cwd or descriptor
beneath a candidate yields one aggregate warning with a count, not one line per
process or an unknown worktree; per-PID detail is behind `gc --full`. Only a
process that could own a candidate counts towards that warning: kernel
credentials that differ from the current user and every root owner put other
users and system daemons outside the cohort, and missing credentials keep a
process in it. No warning is printed when the cohort is empty. Positive
path evidence protects the candidate, and incomplete descriptor evidence or other
unknown custody still prevents removal. The scheduled and low-space sweeps take only what Provenant
made: a worktree or branch of any other origin is listed with its size and left
alone, whatever the foreign policy.
The record Provenant wrote at creation decides the origin, never a path or a name.
- Why: nobody watches that sweep, and a wrong proof there deletes someone's work.
  A person who runs `gc --apply` can read the preview first.

A checkout Provenant made may go before delivery: one that no lane used, or a lane's
own once idle. Its branch then stays, because only landing removes a branch, and work
in the fetched default branch has landed whether or not the forge answers. Anything
in the tree newer than `gc.idle`, an open pull request or an unknown answer keeps the
checkout.
- Why: nothing is lost while a branch holds the commit, and recent files or an open
  pull request mean that someone is still using it.

An error, a cut-off search or an unknown answer always keeps the item and gives the
reason. A path that `keep_paths` names is kept in every mode, with every directory
above it, so it keeps its checkout too. Output that holds a Git repository, bare
ones included, is never deleted. Removal checks the whole checkout again, ignored
files included, just before Git deletes it, and refuses when an index flag
(`assume-unchanged`, `skip-worktree`) could hide an edit. Its commit is pinned
first, unless a protected branch already holds it.

Foreign policy uses verified worktree
creation and lane custody, not a configured path: a verified primary checkout and
managed linked worktrees are eligible whatever the foreign policy, a bound bare
Git owner may collect its linked worktrees and an unbound bare repository may
not. Every output mutation holds writer exclusion and needs a fresh free census.
`gc` also lists stranded work: a worktree with uncommitted edits and no live
holder is kept and reported with its branch, linked issue or PR, change counts
and newest-edit age. An unknown holder is never called stranded, and the
ordinary dirty-work and custody guards still decide removal.
- Why: space recovery must keep evidence and live data while collecting idle
  scratch and both forms of Cargo output.

## Bounded sweeps

The daily sweep that `provenant tick` starts runs at a lower CPU priority (nice 10), as do the Git
commands it starts. Sweeps for low space and `provenant gc` itself keep their priority.
- Why: nothing waits for the daily sweep, while live lanes and builds share its host. Below the free
  floor, space is what they are waiting for.

Each sweep observes the overridable `gc.sweep_budget`, reports its value and
source, and records where it stopped so a later sweep continues there. Its
single-flight guard is released on every exit, and a dead or over-budget holder
is detected with a warning on takeover. Only writers of the lease record take its
short metadata mutex; the holder's fence watcher reads the atomically replaced
record without it, so a read that races a replacement is retried, not read as a
takeover. Recursive surveys persist bounded traversal progress and measurements
so a large tree progresses across passes. A survey snapshot never grants removal
authority: takeover and resumption need fresh candidate custody checks. Each
project scope keeps its own bounded restart record, shared by the pressure and
full sweeps, so unfinished scopes resume independently without growing the
lease record, and an ambiguous cursor restarts its scope from the beginning
rather than skipping work. A cursor saved in a class the current trigger does
not schedule resumes at the next scheduled class after it. The registry
declares a reclaim phase (attempt scratch): it runs first on every pass,
whatever the saved cursor, ahead of the rolling classes, ref retirement and the
scans, so a pass under the free floor always reclaims bytes and they cannot
consume its budget. While rolling classes wait behind it, an applied pass gives
it at most half of the time left, so settled scratch too large for one pass
cannot keep Git worktrees and the other classes from running. The two resume
apart: the reclaim phase has its own saved position, and the cursor resumes only
the rolling classes (a finished cycle starts the next from the top), so a stop in
one never moves the other. Pressure sweeps skip ref retirement, so a full sweep
resuming a pressure cursor revisits the earlier projects' refs when the rotation
wraps.

A sweep that reaches its budget stops retiring refs without a per-ref warning, and
the next pass goes on to the next project, so a repository with more refs than one
pass can read cannot hold the others back; a cancelled store call is cancellation, never a
retirement-authority failure. Within each resume page, scratch
candidates are ranked largest first by a bounded best-effort census; the
sequence cursor still advances past the whole page, so a stop resumes without
repeating work. The candidates are the attempts that both carry the retained
marker and have a scratch root on disk: a scratch root without the marker is not
visited, and a marked row whose directory is gone is not a candidate (the marker
also drives Git cleanup retries and outlives the directory). A measurement that decides a candidate has its own
allowance (half of the time its class has left, or what is left of the preview budget), so
one large tree never leaves the rest undecided: a walk that outlasts it keeps the
tree, reports it and moves on. After collecting, an applied pass
clears the marker of attempts whose scratch is gone and whose settlement owes
nothing more. Each run-store class preview (attempt scratch, provider state,
payload cap) stops at the overridable `gc.preview_budget` (default `1s`,
source reported) and the pass moves on; `gc.sweep_budget`, capped by
`--timeout`, bounds every pass. A budget stop exits 0 with a `GC_BUDGET_STOP`
warning naming the budget, value and source; only an applied pass saves a
cursor. The report carries reclaimed bytes
for every retention class it measured, naming unmeasured classes rather than
reporting them as zero. `check` warns with `ATTEMPT_SCRATCH_HIGH` when measured
attempt scratch exceeds the configured `gc.scratch_warning_share` of free space;
zero disables the warning and positive shares retain their configured precision.
The advisory stale-graph scan, then the dweller census, then the survey of
stranded work, run after the collection classes within the sweep deadline; a cut
scan says so. A preview reads Git worktrees until that deadline and no shorter
one, and counts the registered worktrees it did not reach. The census
caches one bounded observation for the whole pass and reuses it for every
settled attempt and terminal worktree instead of re-walking the process table
per candidate.
A census cut short by its bound or the sweep deadline is reported incomplete;
an undecided candidate is kept, never treated as free. The report names how
many settled candidates the pass decided, collected and deferred, with the
known bytes reclaimed and the bytes still retained, or unknown when retained
bytes were not measured. A preview lists an attempt's scratch whenever its
removal would delete anything, from a read of the tree and never from a
measurement: where the preview's shared walk could not measure it, the entry
stays listed with unknown bytes and the reclaimed total is unknown, not zero.
A view already trimmed to its private Git is not listed. Deferred paths and byte observations refer to
`attempt-scratch/<attempt-id>/tmp`; custody locks remain with the attempt record.
A preview labels reclaimable bytes and candidates it
would collect; a class not reached is reported as unmeasured. Partially removed
bytes count as reclaimed, never as retained.
- Why: a large or abandoned sweep must not prevent later collection, a slow
  census must never spend the budget that collection needs, and a preview,
  which cannot resume, must still reach later classes.

Collection belongs to [worktrees](supervisor.md#worktrees) and
[state retention](state.md#retention-keeps-evidence).

## Floor-triggered and joined sweeps

`gc.free_floor` is overridable and its effective value and source (compiled
default, host setting or config file) are reported by `provenant gc` in both
human and JSON output. Lane launch already starts a bounded sweep when free
space on the state volume is below the floor; settlement does the same through
the cleanup worker, so no daemon is needed. Above the floor, or with
`gc.schedule = false`, a checkpoint starts nothing.
- Why: a host that fills up between daily ticks still recovers space, while a
  healthy host is never swept merely because a lane started.

The daily sweep collects whatever the free space: the floor decides only whether
these checkpoints add a sweep.
- Why: settled scratch and finished worktrees are due by age, and waiting for a
  full disk left them uncollected on every host with room to spare.

An explicit `provenant gc --free-floor SIZE` that finds the single-flight
lease held joins that sweep for up to the configured `gc.sweep_budget`, then
runs its own collection on the freed lock with the budget the join left over.
It never turns a busy lease into a successful empty skip: if the bound expires
it fails with the wait and the fact that this invocation collected nothing.
The lease record does not carry a holder name, so neither does the failure.
- Why: the operator who asks for space back must see either a real result or a
  failure, not "sweep already running; skipped" with zero bytes.

## Removal record

Each applied pass appends one line per removal to `<state>/gc/removed.jsonl`
(`provenant.gc-removed.v1`): the time, what ran the pass (`schedule`, `pressure` or
`command`), the class, the path or ref, the bytes when measured, the commit for a
worktree or ref, and why it was allowed. Classes that report only a count get one
line with that count. Lines are written when each class ends, and for Git worktrees
when each project ends, so a later failure cannot lose them. The file is never
rewritten or expired. A line that cannot be written is a retention error, not a
reason to stop.
- Why: a scheduled pass has no reader, so its report alone leaves no way to find out
  what it took.

## What was not collected

Every gc report lists the candidates it deliberately kept: path, class,
observed bytes (or an explicit unknown), and the reason — live holder,
uncertain custody, an undecodable attempt record awaiting liveness disproof,
retained evidence, unmerged work, held Cargo lock, recent
write and similar. Bytes already measured for attempt scratch and Cargo
targets are carried into those rows; where only a class total was measured,
the row reports that total. A kept worktree's row gives its own reason, and the
summary says how many registered worktrees the pass did not reach, so a pass that
ran out of time never reads as one that found nothing. A measurement that cannot report bytes says so
rather than claiming zero. JSON and `gc --full` give one row per candidate;
the default human view aggregates by class and reason so the lines survive its
compact clip.
- Why: collection must preserve evidence and live data; naming what stayed is
  what lets an operator act on it.

## Dispatch and new-build pressure

Submission, admission and new builds take one decision, `DiskGate::decide`: the
thresholds from `GcSettings::disk_limits` plus the strength of the declared
`DISK_FLOOR` policy rule. `gc.free_floor` defaults to 1% of the state volume,
capped at 5 GiB. Below `gc.free_floor` it warns and proceeds. Below
`gc.critical_free` `DISK_FLOOR` decides: it warns and proceeds by default for
every lane class, `policy.DISK_FLOOR = "refuse"` holds new work and `"off"`
silences it. Messages report available bytes, both thresholds, their sources and
the `provenant gc` remedy. Running builds continue, and builtin sandbox-off
preparation takes the same decision against its target volume. A record that
cannot be written still fails as a data-integrity error, outside this decision.
- Why: low space is not a hard boundary
  ([ADR 0035](../adr/0035-three-hard-boundaries-and-flexible-everything-else.md)),
  and a host that wants a hard floor declares it.
