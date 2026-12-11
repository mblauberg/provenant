# Supervisor and confinement

Owner: `crates/supervisor` (custody), `crates/confinement` (permissions,
evidence, worktrees), `crates/os` (bounded I/O and execution)
Anchor: `crates/supervisor/src/custody.rs`, `crates/supervisor/src/machine.rs`,
`crates/confinement/src/permissions.rs`, `crates/confinement/src/worktrees.rs`

Supervisor holds a provider's process, output and custody through durable exit
publication; confinement turns an authorised plan into filesystem, Git, network
and provider permissions. Wiring and platform limits are in the
[crate notes](../../tools/front-door/crates/supervisor/README.md). Paths are
relative to `tools/front-door/`.

## Custody

### Custody, not activity

The guardian does only what a provider cannot do for itself: start it with its
environment, wait for its exit on events, end the lane's own process tree,
record exit and settlement durably, and hold the writer, credential and
authority boundaries. It does not judge CPU activity or progress, sample disk,
or match command names. It supplies captured output activity to Run's holder,
which applies the configured silence policy described below.
- Why: the live guardian observes output and can give Run a bounded policy tick
  without a separate host daemon.
- Owner: `crates/supervisor/src/guardian.rs`

### Closed stop reasons; natural exit wins

Only `ProviderGroup::stop(StopReason)` signals a provider, and `StopReason` is
closed: cancellation, steering, the wall-clock deadline, a writer's token
budget or context handoff threshold, protocol rejection, a supervisor signal
and post-terminal cleanup. Silence, inactivity, capture failure, ENOSPC and
failed publication are never stop reasons, and there is no startup deadline. A
natural exit wins over a late cancel or deadline, and host sleep cannot extend
the deadline.
- Why: a bookkeeping fault or slow start must never kill a healthy provider.
- Owner: `crates/supervisor/src/machine.rs`

### Signals need proven identity and scope

The PID stays reserved until the handle is reaped last. Only these may be
signalled: the unreaped provider, its group while the leader is unreaped,
descendants with retained proof of provider ancestry, and escapees proven by the
attempt's sandbox mark. Every signal revalidates the full native identity. A
census listing or cwd observation never grants signal authority.

On macOS, however the provider ends (natural exit included), cleanup ends the
lane's own tree with TERM, then KILL after the descendant grace, so background
services an unsandboxed lane starts end with it. A live graph child is a
separate attempt, never a cleanup candidate, and cannot withhold a lane's
signals or custody release. Recovery after guardian loss signals only recorded
descendants whose identity still matches and live processes carrying the
sandbox mark.

A launch is named by its attempt's `WorkKey`; the launch summary records the key
and the launching build's version and source digest. A supervisor restart finds
a live writer by the key through the attempt row.
- Why: signalling a recycled PID or a sibling's group kills unrelated work, and
  a lane's backgrounded loops must not outlive it.
- Owner: `crates/supervisor/src/process_os/`, `crates/supervisor/src/custody.rs`

### Read-only writer presence

Status reports a writer live only when the guardian's or provider's exact
recorded identity (boot, PID, native start) is present and non-zombie. A changed
boot proves the old tree gone. Same-boot absence, missing or malformed
checkpoints, reused PIDs, inaccessible processes and incomplete censuses are
unknown, because the checkpoint can predate a fork the census cannot identify
after reparenting. A sealed process exit reports settlement pending. Status only
projects these facts; scoped reconciliation rechecks custody before changing
attempt state.
- Why: a dead guardian or recycled PID cannot hide a surviving provider child,
  and uncertainty must not become a running writer or an unsafe retry.
- Owner: `crates/supervisor/src/custody.rs`, `crates/run/src/controls.rs`

### Attempt silence is reported; action is opt-in

`providers.<id>.stall_after_seconds` (compiled default 1800, `0` disables) is
the silence threshold for a running attempt on that route. The threshold counts
from the last output, or from the provider start when it has emitted nothing.
Queued time is never used to measure silence. A live attempt past the threshold
is reported as
stalled with its last-event time in `status --json`, in `wait` and in the chair's
digest. The effective threshold and its source appear in `run --explain` and on
the lane's recorded limits.

Detection is read-only and warns with `PROVIDER_STALLED`; it never signals a
provider. `providers.<id>.stall_policy` defaults to `report`. Only an explicit
`steer`, `retry` or `fail` acts, and every action warns first: `steer` queues one
steering turn for that attempt; `retry` and `fail` stop the provider through
run-side custody. The guardian periodically supplies live activity to Run's
holder, which applies the policy; recovery may repeat an interrupted action.
`retry` seals a
typed `provider_stalled_retry` intent that advances the graph to the next route
within its retry budget; `fail` settles with the typed `provider_stalled` cause
and stays terminal.
The warning is recorded on the attempt before any stop or steer request, so it
remains visible in status after the detached guardian has acted. A stop intent is
sealed before requesting custody, and reconciliation retries
an interrupted request. Settlement attributes a stall stop only when custody
observed the supervisor signal; a natural exit or cancellation keeps its cause.
Steering uses an idempotent operation and records completion after queueing.
Silence remains distinct from the guardian's existing supervisor-signal stop reason.
- Why: a quiet provider must be visible to a chair within a bounded time, but a
  slow or thinking provider must not be killed on a guess.
- Owner: `crates/run/src/controls.rs`, `crates/run/src/limits.rs`,
  `crates/cli/src/run/status.rs`, `src/status_wait.rs`

### A quiet provider after done is ended

Some provider CLIs stay alive after their final turn, for example while they
wait on a background shell job. Once a lane's accepted declaration is `done`
and its live provider has been quiet for `lanes.done_exit_grace_seconds`
(compiled default 45, `0` disables), Run's holder requests a custody stop with
the typed `declared_done` reason. Only when that request owns the attempt's
stop does it warn `LANE_EXIT_AFTER_DONE_FORCED`, naming the grace and its
source; a stop that already won keeps its reason and nothing is announced. The guardian ends the
provider tree through its ordinary TERM, descendant cleanup and KILL path.
Quiet counts from the later of the declaration and the last output, so a
provider still writing after done is never cut off. The only adapter part is a
turn-finished hint from the provider's frame decoder (OpenCode's
`background_wait` frame), which shortens the grace to 5 seconds and never
lengthens it. The hint is shared across the provider's streams: any later
output on any stream withdraws it.

Settlement reads a `declared_done` stop with a valid `done` declaration as a
natural completion, class `completed_after_done`, and records the completed
stop on the decision. One exit rule, applied by the settlement decider, at
publication and on every read, accepts a success or review whose provider exit
was a signal or non-zero only through such a completed stop (`declared_done` or a token-budget stop after a
valid `done`) or a class that settles as succeeded, so a writer-validation veto
still publishes as review. A failure cause the decoder found, such as an
identity mismatch, is never cleared by the stop. The TERM's signal exit is neither failed nor cancelled, the
declaration supplies a missing or cut-off answer, and writer harvest, import
and delivery run as for a provider that exited on its own. Writer validation can
still veto the success. The stop never upgrades a declaration other than `done`.
- Why: a lane that has finished must not hold its graph open on a provider that
  never exits, and the fix must not depend on each adapter's exit quirks.
- Owner: `crates/run/src/done_exit.rs`, `crates/run/src/holder.rs`,
  `crates/supervisor/src/guardian.rs`

### Tick-driven settlement

`provenant tick` queues recovery for settling and unattended attempts in every
registered project from one bounded process census per pass; a binding whose
common directory or verified primary checkout is gone is reported once with
`PROJECT_ROOT_VANISHED` and the `provenant gc --apply` unregister command, then
skipped, and a failed project never blocks the others. A temporary checkout can
vanish while its separate Git common directory survives: that project has no
root to settle and is skipped without failing the task. A sealed exit stays settlement evidence when the census
is unavailable. Unknown attempts get proof-only recovery: the original guardian,
custody and attempt holder locks and a fresh empty worktree census must prove
absence before same-boot settlement, and unknown evidence never clears custody.
Repeated ticks reuse the recovery backoff, worker marker and native locks. The
guardian persists a failed terminal publication in the scoped settlement
journal, so status explains the pending settlement without stderr.
- Why: losing the guardian must not lose the automatic path to a terminal
  attempt.
- Owner: `src/tick.rs`, `crates/run/src/controls.rs`,
  `crates/supervisor/src/settlement_progress.rs`

### Explicit abandonment

`provenant reconcile --abandon` lets a chair abandon a nonterminal writer with a
reason only when its presence is not live, its native writer lease is free and
the worktree process census reports `Free`. A removed worktree is a decidable
census root: a process is inside it only when its path lies under the removed
path, so system processes elsewhere no longer leave it unknown. Same-boot unknown presence needs
both exclusion and positive non-occupancy evidence. Live presence, held
exclusion and any non-free or incomplete occupancy refuse with typed blocking
evidence. This does not change the proof automatic reconciliation needs.

The loss intent is durable before the attempt is committed `lost`; repeating an
interrupted abandonment with the same reason finishes it, and an incomplete
intent stays visibly settling. Abandonment warns and retains all attempt
evidence, scratch, worktree contents and private Git. A never-dispatched queued
attempt keeps its evidence-preserving cancellation. A settled writer attempt whose
retained fence is missing is not corrupt: abandon completes it, leaves the worktree
and its uncommitted files untouched, and warns (`ABANDON_RETAINED_FENCE_MISSING`)
with the custody slot that was to hold the fence.
After settlement, a removed
checkout whose Git registration proves this lane's ownership is pruned: only
that one admin directory is removed, so its branch is no longer reported
checked out at a missing path and no other registration is touched. A
registration that is locked, ambiguous, unreadable or owned by another attempt
is never pruned here; abandonment still settles and warns with the exact
`git -C <common> worktree prune` remedy. A prune failure cannot undo the loss
outcome.
- Why: an incomplete process census must not become permission to reuse a
  worktree; a missing fence must remain releasable, and a settled lane must not leave a stale registration that blocks
  creating a worktree for its branch.
- Owner: `crates/run/src/settlement.rs`, `crates/cli/src/run/reconcile.rs`,
  `crates/confinement/src/worktrees/owner.rs`

### Guardian holds custody past its owner

The guardian keeps the provider, attempt lock and writer lease after its owner
dies. Secrets travel in memory and pipes, never argv or disk. A missing launch
acknowledgement is an unknown launch, never permission to launch again. Writer,
custody, port and directory descriptors close on provider exec; only explicit
executable inputs (secrets, confinement profiles) cross, so a service a provider
detaches cannot retain the lane's writer lease.
- Why: losing the caller must not lose custody or double-launch a writer.
- Owner: `crates/supervisor/src/guardian/`

### Idle full-census backstop

The full host census is a backstop, not the watch. While the watch set is
proven complete — every known live identity carries a healthy kqueue
fork/exit watch and no event has been missed — an idle lane takes a full
census at most every 30 seconds; process events still trigger a scoped
walk at the 100 ms walk rate. Any missed event — an overflowed event, a
fork or exit that sent no event because it beat watch registration, a
failed watch registration or a failed reactor — forces a prompt full
census (that turn, or the next walk when registration itself reports the
miss) and drops the lane to the five-second full-census cadence until a
full census re-registers every identity cleanly and the set is proven
complete again. Retained custody looks on the five-second backstop
throughout: its writer release is outstanding, so it never takes the
thirty-second stretch, and a missed event there drops it to the one-second
observation cadence with a prompt look. Cleanup, exit and quiescence proof
never read the backstop: each pass takes a fresh full census, and release
still needs two complete censuses showing no survivor.
- Why: with a proven-complete watch set nothing watched can fork or exit
  silently, so five-second host censuses per lane only re-proved the last
  proof; a missed event removes that proof and must shorten the backstop
  at once.
- Owner: `crates/supervisor/src/guardian.rs`,
  `crates/supervisor/src/guardian/cleanup.rs`

### Quiescence before release

A writer stays fenced until the provider is reaped, two complete censuses show
no surviving member or escapee, and a fresh lock on the original holder inode
succeeds. Failed, racing or incomplete reads keep the fence; only a recorded
decision with matching authority clears one, and that decision permits no
signal. Guardian loss leaves the durable unresolved reservation fenced against
every new attempt even when the kernel lease is free.

At the first cleanup deadline one diagnostic census per guardian names
observable PIDs, command names and open writer-lock paths with a reconcile
action. The bounded observation is persisted in the process exit so status can
still name survivors after the guardian is gone; an owner found only by its
open descriptor is reported as ownership unproven. An open path is not proof of
lock ownership; unknown holders stay explicit uncertainty; a timeout alone
never authorises settlement or an unrelated signal. This observation covers the
custody writer-lock path, not arbitrary repository locks, and cannot be persisted
when the guardian dies before publishing an exit. The durable attempt tag
recorded at spawn narrows this: a detached process is named in status from its
recorded group/session or its inherited mark, though an OS mark is required to
reap one that setsid leaves outside the recorded tree.
- Why: a leftover descendant could still write the worktree, and a chair
  cannot clean up what status no longer names.

The provider's identity gate stays closed until the guardian has durably
published the attempt attribution and provider identity in the reservation.
Failure to publish rejects the still-gated spawn. The record names the boot,
process group and session, and whether an OS containment mark is in effect. The
provider also receives the attempt id as an internal, non-secret environment
mark, inherited across fork, exec and setsid. Recovery reads that mark from
`/proc/<pid>/environ` on Linux and `KERN_PROCARGS2` on macOS. A host with no
containment warns once per change with the setting source
(`LAUNCH_PROCESS_ATTRIBUTION_NONE`, default `warn`, configurable off);
`config show --full` names the setting and its layer. Where an OS mark survives
a double-fork and setsid, recovery reaps marked escapees. Without one, the
recorded group/session and the inherited mark still let reconcile name a
detached process after guardian death: it is reported in status as an escaped
PID (and named in a settled exit's `unresolved_pids`) but never signalled,
because attribution alone does not prove ownership. If the operating system
cannot expose a process's arguments or environment, that process cannot be
matched by its inherited mark. An `ORPHAN_PROCESS_ATTRIBUTED` attempt warning
keeps the PIDs visible in status while the fence holds.
The emitted typed warning identifies this observed condition with a detected
source and the attempt as its subject.

When a lane is killed before its guardian can publish an exit, `reconcile` ends
its recorded process tree under writer exclusion once the guardian's published
identity is proven absent. Reap candidates are the provider and descendant
identities the reservation recorded and live processes carrying the attempt's
sandbox mark; each identity is revalidated before TERM and again before KILL. A live guardian fences the
reap, a survivor keeps the attempt fenced and is reported with its PID, and no
exit is invented. Live processes found only by the durable group/session tag
join that report, never the signal set. Bare PIDs, process groups, sessions and
descriptor paths grant no signal authority.
- Why: an account-limit kill must not leave a detached service holding the
  repository's heavy lock, but a recycled PID or a sibling's process must never
  be signalled to clear it; an unsandboxed host must still name what it cannot
  prove.
- Owner: `crates/supervisor/src/custody/orphans.rs`, `crates/run/src/controls.rs`,
  `crates/run/src/launch.rs`

### Retention is bounded and event-driven

While retaining unresolved custody the guardian blocks on process, cancellation
and signal events, with the retained five-second observation backstop above
bounding its timer-only looks. Its reactor latches every
kqueue edge until the loop that acts on it takes it, and a supervisor signal
stays visible to every later loop. A supervisor signal during cleanup or
retention gets one more bounded stop (TERM, grace, KILL); then the guardian ends
retention and exits. Retrying an undurable reservation or exit publication
stops after a bounded time once a supervisor signal has latched; the previous
reservation or the exit's `publication_pending` marker stays the fence.
- Why: kqueue reports each edge once, and retained custody can last hours with
  one guardian per lane.

`domains.run.retained_custody_seconds` bounds retention. The launcher resolves it
because the guardian cannot read config; unreadable run settings warn
(`LAUNCH_RETAINED_CUSTODY_LIMIT_OR_WARN_DEFAULT`) and keep the default. The
unresolved exit carries a `retention` record (guardian identity, start, limit)
and `provenant status` names the guardian only while its exact identity is
alive; otherwise it points to `provenant reconcile`. When retention ends with the
exit unresolved, the `retention` record adds an `ended` object with the reason, time
retained and a diagnostic blocker (`RetentionBlocker`). Past the limit the
guardian exits `timeout` with code `RETENTION_LIMIT`; other guardian faults use
`SUPERVISOR`. Ending retention signals and removes nothing: the unresolved exit
and reservation keep the writer fenced, and `provenant reconcile` ends only
proven orphans.
- Why: an orphaned guardian must not hold a lane indefinitely, and the fence,
  not the guardian, protects the worktree.

### Durable exit publication

The initial exit record is published without replacing an existing one, after
what it references is durable. Run pins an immutable provider-exit snapshot
before committing its outcome; later cleanup may replace only the process-exit
observation. A failed publication keeps custody and retries; an unconfirmed sync
is `durability_unconfirmed`, never absent. Captures and frames are bounded; an
oversized frame is decoder loss, never a fabricated terminal event.
- Why: a lost or overwritten exit record loses the only proof of outcome.

### Writer reservation and settlement

The writer reservation is published before spawn and cleared only after
quiescence and run's terminal commit, or an authorised reconcile; the worktree
flock stays held through import and [publication](run.md#publication-order). A
missing or malformed reservation refuses automatic recovery of that attempt;
[explicit abandonment](#explicit-abandonment) instead requires native exclusion
and positive worktree non-occupancy. Scratch deletion needs a verified
settlement commit. A pre-lease reservation whose launch never produced a holder
remains fenced until reconcile or applied GC obtains writer and holder exclusion.
They discover reservations even without an indexed attempt. Reconcile recovers
proven orphans before scanning indexed runs, so a recovered reservation is not
reported as a missing run. Host-wide GC scans project directories in the shared
worktree registry alongside its other entries. For an orphan, they withdraw an
unbound preparation or a bound never-spawned reservation only after proving the
attempt row absent; a bound record must match its private attempt directory and
hold its custody lock. An unbound record cannot identify its store, so another
possible nested store keeps it fenced. Attempt evidence is retained. Any
unproven case stays fenced, and a holderless legacy reservation is never
presented as work for a previous version.
- Why: a writer must never be freed on a partial or forged settlement, and a
  holderless legacy reservation must not stay fenced with an unreachable remedy.

### Stable locks and atomic writes

Lock inodes are never unlinked while held, and acquisition never revokes or
steals a lease. Authoritative writes are private temporaries, synced, renamed
atomically and followed by a parent sync. Owner records carry no PID-derived or
replayable authority.
- Why: a recreated lock inode lets two owners hold one lock, and a crash must
  leave the old or new file whole.
- Owner: `crates/os/src/fs.rs`

### Build context

Lane verification follows the project's `verify.lane` declarations and local
policy. The chair's host-owned warm check and `provenant verify` tiers use the
`slots` strategy, bounded by `[admission.build].slots`; layered `build.*` ports
are in [state](state.md#configuration).
- Why: one host build model keeps lane custody independent of host compilation.
- Owner: `src/admit.rs`; `src/verify.rs`; `crates/run/src/build/`

## Permission policy

Lane profiles start open and deny the boundaries
([ADR 0040](../adr/0040-open-lane-policy-with-explicit-boundaries.md)).
`ResolvedConfinementPolicy` composes the host's optional restrictions, the
lane's network selection and the provider's authentication and offline
preferences; admission and rendering consume the same resolution and retain its
sources. An absent optional setting leaves files, tools, local services and
network open. Capacity settings warn by default; a configured stop stays
distinct from a mandatory boundary refusal.

`lanes.access` ([ADR 0042](../adr/0042-lane-access-host-by-default.md)) selects
credential treatment. `host` (the default) uses native provider homes, skill
discovery and login state, and a credential overlap warns with path, access and
source, then continues. `isolated` uses private per-attempt state and refuses
overlaps. Under isolated access every credential declaration is enforced
independently: an exception for an enclosing runtime, package or authentication
root cannot open a nested declared store, and a lane cannot hard-link a file in a
credential root, the shared Git control directory or another lane's worktree.

OpenCode under host access attaches to the host service when available and
resumes by recorded session ID in the host store; an unavailable prior session
warns and starts fresh, and without a service it warns and runs standalone.
Attached tools run in the host service process, outside the lane's confinement;
standalone tools stay under the lane profile. The client needs loopback access.

### Host inventory problems stay local

Host confinement inventories registered projects, worktree allocations, owned
worktrees and writer custody. A binding whose common directory is gone protects
nothing and is skipped by launch confinement, settlement and forge polling. A
binding whose verified primary checkout has vanished while its common directory
survives is skipped by settlement and forge polling, which report it once with
`PROJECT_ROOT_VANISHED`, the `provenant gc --apply` unregister command, and no
per-tick task failure. A present project whose layout cannot be read warns
through launch preparation and protects that project's root, so it never refuses
an unrelated launch. An
unusable sibling entry is protected as a denied root and reported through the
host warning channel with its path and reason; it never refuses an unrelated
launch. If the entry's directory cannot be named, inventory refuses with that
path and stage. The selected writer's own slot stays fail-closed, including
unresolved guardian evidence, until reconciled.
- Why: retained sibling evidence must not become a host-wide launch outage.
- Owner: `crates/confinement/src/permissions/policy/host.rs`,
  `crates/supervisor/src/custody.rs`

### Plans refuse unsafe roots

Confinement refuses traversal, symlinked state or lock leaves, grants that
enclose a declared credential root, broad home or tmp grants and Git-internal
roots. Credential declarations name concrete resolved paths and sources:
built-in secret stores, provider configuration and data stores, every
registered account's stores and the resolved Cargo home's credential files. For
HOME-rooted accounts only the adapter's client state and declared credential
files are stores, never the whole home. `CredentialRoots::select_refusal` names
the most specific declaration (exact match, then deepest enclosing or enclosed
store, independent of declaration order). Every declaration is kept whatever its
order or spelling.

Under isolated access:
- A store, or a declared credential file from an adapter or host inventory
  (including per-account tokens and refresh locks), equal to or inside a lane
  root refuses the launch, naming origin and path. The declared path and its
  resolved target are both checked, so neither symlink direction evades it.
- A store holding no lane root keeps whole-subtree denial. A store enclosing
  lane roots keeps it minus validated carve-outs for lane, executable,
  runtime-read and tool-execution grants. Each carve-out is a strict descendant
  of the store, encloses no other store, and confers read and execution only;
  writes stay limited to lane roots and selected authentication refresh.
- An enclosed exact credential endpoint keeps its denial and a grant at the
  endpoint refuses. Read and execution grants may enclose an exact credential
  file; writes and lane authority enclosing one refuse.
- Selected authentication keeps exact-file access. Adapters declare the selected
  identity's exact endpoints (database sidecars included) and stage only those
  into private authentication state; a broad configuration grant cannot reopen
  a shared store. Input materialisation refuses enclosing endpoints, since
  staged copies lose the sandbox denial.
- A directory link under a store also denies its resolved target outside HOME;
  an overlap with lane authority refuses.
- Skill snapshots use `CredentialRoots::skill_entry_refusal`: every declared
  nested store and exact endpoint stays out of staged setup bytes, including
  unselected accounts' declarations and their aliases.
- Mandatory denials render from `DenialRoot` independently of grant validation
  and may cover HOME without relaxing broad-grant validation. Ancestor metadata
  stays available for traversal; contents and extended attributes stay denied.

Under host access an overlapping or unresolved credential root, and an optional
project path inside one, warns with path, access and source and continues; host
profiles omit credential, keychain and process-inspection denials. A component
named `.claude`, `.codex`, `.cursor` or `.gemini` is no credential boundary, and
overlap with project-local agent configuration warns only when
`policy.CONFINEMENT_SOURCE_AGENT_CONFIG_NONE` is enabled. A verified linked
worktree is admitted at its real path wherever it lives. Git markers, common
directories and private worktree Git directories keep their hard hold. Declared
worktree allocation roots stay protected from extra host write grants, even
before they exist.

Unsupported confinement fails honestly and never widens a selected profile. An
inherited OS sandbox does not prove equivalent protection; a route chosen by
host default or explicit off may keep one only when no explicit restriction or
parent floor requires a profile, and its receipt reports inherited enforcement.
`run --explain` shares these checks and reports credential admission as
`pending_route` until launch preparation resolves the route's access.
- Why: one broad grant silently voids the boundary.
- Owner: `crates/core/src/roots.rs`, `crates/confinement/src/permissions.rs`,
  `crates/cli/src/run/provider/confinement.rs`, `crates/providers/src/skill_stage.rs`

### Shared Git metadata is read-only

Each writer owns an attempt-private Git view with separate refs, index, objects,
configuration and credentials, using the repository object store as a read-only
alternate. The view's common directory carries an `objects/info/alternates` that
points at the view's object store, so a tool borrowing it finds every object its
refs name. A lane can write to that file in its own scratch, so the scratch proof
compares its bytes before it frees a view. The repository's refs, config,
alternates, hooks and admin metadata stay read-only to lanes. The host imports
verified objects and moves the branch by compare-and-swap ([launch custody](run-launch.md#admission-and-custody)). The
lane Git wrapper binds commands that implicitly target its worktree; commands
with an explicit repository selector, other repositories and transport endpoints
pass through unchanged. The bound private Git directory is a registration below
the attempt's private common directory (`worktrees/lane`), with its backlink and
head, so `--git-dir` differs from `--git-common-dir` and `git worktree list`
resolves the lane checkout. Tooling that clears `GIT_*` and re-enters through the
shim still sees an ordinary registered linked worktree; refs, objects and the
index stay in the attempt's private store. The wrapper unsets `LEFTHOOK` and
warns then refuses `--no-verify` and `core.hooksPath` overrides before
forwarding; a trailing value-taking option still reaches Git instead of
aborting the wrapper. An adapter without a shell prefix gets a shell-startup
shim in its scratch directory: `ZDOTDIR` and `BASH_ENV` point at files that
source the user's own startup files (`ZDOTDIR` or `HOME`, and any existing
`BASH_ENV`) and then put the lane `bin` directory back at the front of
`PATH`, so a dotfile `PATH` edit cannot put the host's Git ahead of the
wrapper (#4170). Interactive and login bash ignore `BASH_ENV`, so the lane
also exports a bash function `git` (`BASH_FUNC_git%%`) that runs the wrapper;
a function outranks `PATH` in every bash startup mode. The selectors stay in
the wrapper rather than the lane environment because an exported `GIT_DIR`
would retarget every repository and transport the lane touches. Settlement's
[private-view integrity check](run-settlement.md#private-view-integrity) is the
backstop for any path that still reaches the host's Git. A path the shell cannot quote warns
`LANE_SHELL_STARTUP_OMITTED` and launches without the shim.
- Why: ordinary Git and repository checkout guards work in the lane while
  hooks cannot be skipped and other lanes' refs and the host's Git behaviour
  stay protected.

### Native environment and sandbox tool stores

`base_env` inherits the host environment under host access, sandboxed or not;
isolated sandboxed lanes get a minimal reconstructed one and
`strip_hosted_credentials` filters hosted-cloud variables. Sandboxed lanes use a
private TMPDIR. `FilteredLanePath` owns the lane PATH: the retained requester
PATH, else the captured host search path, else the process PATH only without a
host handoff, minus directories and executable symlink targets under the primary
project and selected worktree. Account and model probes, bare commands and
native launches share it, and PATH adds no filesystem or executable grant. Graph
retries capture PATH before changing state and save it with the retry patch under
one journal lock; a capture failure leaves the previous binding intact. Remote
peers record their own PATH at ingress.
`HostLaunchContext::provider_path_environment` captures the SSH agent selector
across custody; host access under a sandbox grants the exact resolved socket.

Provider preparation may select an account-specific home or redirect state and
cache paths in either mode; credential values stay in the live launch, never in
prompts or receipts. Native launches skip skill copies, tool dependency
discovery and credential symlink inventory. Isolated sandboxed lanes stage
skills, discover tool dependencies and credential aliases, and report omissions
in one warning. Cargo registry and Git sources are writable unless
`domains.fabric.lanes.cargo_source_writes` is off; Cargo credentials are denied
under isolated access. Package caches the host later runs unconfined (pnpm, npm,
Node) stay read-only; a read-only lane's build output stays in attempt scratch and a writer lane gets no Cargo target.
- Why: native lanes use ordinary tools and login state; sandboxed lanes keep
  source sharing explicit and build output isolated.

### Network, IPC and process information

No lane reaches the peer agent's socket. Ordinary system and process metadata
queries stay open; arguments, task information and memory from outside the
lane's sandbox stay private. Same-sandbox process queries and signals remain
available. SysV IPC is host-global on macOS, so same-user IPC isolation needs a
separate OS user or VM.
- Why: the peer agent relays to unconfined children, and Seatbelt can enforce no
  more.

### Lane process-tree memory interface

The interface reads a host-sampled snapshot of the lane's own descendants
without process-listing authority. A missing, stale, incomplete or unsupported
sample is unavailable, never a partial tree or zero memory; the sample is
periodic observation, not an atomic census or a memory limit. Sampling runs only
when `domains.run.resource_sample_interval_ms` is set or an admission class has
`memory_per_slot`; otherwise `PROVENANT_PROCESS_TREE` is unset. The launcher
resolves the interval for the guardian, which reads no config; unreadable run
settings warn (`LAUNCH_PROCESS_TREE_INTERVAL_OR_WARN_NONE`) and launch without a
sampler.
- Why: a memory guard that reads lost observation as zero would approve a
  runaway build.
- Owner: `crates/supervisor/src/process_tree.rs`, `src/process_tree.rs`

### Disclosure and safe Git evidence

`redaction` is one sourced setting, `off` by default
([ADR 0035](../adr/0035-three-hard-boundaries-and-flexible-everything-else.md)).
An unrecognised value warns and falls back to `secrets`, naming the restrictive
value; only an absent value takes `off`.
Under `off` nothing is masked and no per-field warning appears; `config show`
reports the value and source. `secrets` masks credential values and token
shapes in text leaving the host: GitHub publication, cross-host peer and relay
projection, fixture export and configuration history. Local output and
diagnostics stay raw under both modes, and model, effort, adapter, alias, name,
tier, account label, source, pool, path, worktree, stage, graph and node names
are never hidden. Raw and exported bytes carry separate lengths and digests,
and a failed projection withholds the affected publication. In-memory Debug
masking, fence-token argv masking, the GitHub token receipt and chair checkpoint
scoping are unconditional and are not output policy.

Provider stdout and stderr are retained losslessly in bounded host-owned private
capture, and JSONL frames are decoded without rewriting their bytes; malformed
retained frames are evidence defects. Capture and local settlement never modify
provider continuation state.

Host Git runs with hooks, filters, fsmonitor and external programs off and
refuses configuration from a lane-writable include. Host delivery pushes once,
from the host; under isolated access a remote URL with userinfo, query or
fragment is refused, and under host access it warns.
- Why: repository content and lane output are attacker-controlled input to the
  host.
- Owner: `src/lib.rs`, `crates/run/src/holder.rs`, `crates/redact/src/lib.rs`,
  `crates/confinement/src/publication.rs`, `crates/confinement/src/utility.rs`

## Worktrees

### Managed writer path owner

`run --branch` resolves root and ports from the primary checkout whatever the
cwd; a relative `--worktree` stays cwd-relative.
- Why: the two roots differ.
- Owner: `Context::open`, `bind_launch_controls`

### Shared occupancy; removal never forces

Git's own inventory is the worktree registry, and occupancy is a shared lease:
any number of lanes may hold one worktree, path claims are advisory, and a live
conflicting writer is not excluded by Provenant. Attempts own separate Git refs,
indexes and object stores, so a commit cannot take a sibling's staged snapshot.
Host publication uses expected-old-tip compare-and-swap after verification. A
diverged lane tip is merged and published when the merge is clean. A lane rewrite
replaces the unchanged custody-pinned launch tip with a warning and a recovery ref; a later host
tip takes the merge path regardless of remote-tracking refs. A conflict (a path a
configured merge driver would merge conflicts too, because the host never runs one),
unrelated histories or
`lanes.history.rebase = "refuse"` retains the lane's private commits and names
the cause. Each attempt holds its own holder lease;
proof that a sibling settled never releases another attempt's custody. An
unscoped budget commit needs durable proof that no sibling shared the worktree;
shared attempts report typed leftover paths instead.

Removal needs exclusive occupancy, zero live holders and no unresolved
reservation, and terminal outcome publication alone does not release custody.
Under exclusion removal checks native cleanliness and every recorded attempt
index; staged work or uncertain index identity retains the checkout.
`worktree remove` refuses the primary, a live writer or an observed process, and
has no force. Dirty work needs explicit discard with its recoverable archive
captured first; a branch is deleted only with current landing evidence or
explicit discard. A persisted writer reservation stays a custody fence while its
kernel lock is absent, until run-owned reconciliation settles the attempt. Named
removal without current landing or subsumption proof returns
`WorktreeError::UnprovenLanding`, naming the branch and missing proof, with the
explicit-discard command; `IdentityChanged` means a changed identity or
observation, never missing landing proof.
- Why: removing a tree under a live writer destroys its work.
- Owner: `crates/confinement/src/worktrees.rs`

### Unreadable processes need positive non-occupancy evidence

A root is `Free` only when every possible writer was observed completely with
stable identity; a placed occupant makes it `Live`, and a failed or partial
query leaves it `Unknown`, never empty. A process that exited during the census
is not a possible writer: an `ESRCH` (or equivalent vanished) result from an
executable or descriptor query followed by a recheck finding the process gone
is absence, not incomplete evidence; a same-identity zombie is also absent. A
conflicting or reused PID remains uncertain. Every census excludes the calling
process and its verified descendants, including short-lived children spawned
for its own work. For each unreadable process the census
first computes placement evidence for *every* root from its readable cwd and its
descriptor paths by directory identity, the same `(dev, ino)` ancestor test used
to place a live path. A cwd equal to or beneath a root is inside it; a cwd of
`/` or any other ancestor, and a cwd outside every root, are outside. Two causes
stay distinct. A process whose own occupancy path cannot be placed (for example
a descriptor beneath a non-directory, such as launchd's) is one excusable
failure, but positive cwd or descriptor placement still wins for every arm. A
root whose own identity or metadata cannot be read makes placement undecidable
for that root: it fails closed for every arm including a configured entry,
blocks every excusal, and keeps that root `Unknown`. Only then may a typed
policy excuse the process. Three policies exist: a listed service uid whose
real, effective and saved uids are all stable system uids foreign to every root
owner is consulted for every failure class (descriptors EPERM, unplaceable
process path, cwd unreadable), never for a human uid or the owner; an owner-uid
process with EPERM descriptors is excused only when its platform signature,
executable under `/usr/libexec/`, `/System/Library/` or `/usr/sbin/`, and
readable cwd outside every root all agree — all three credentials must be owner
uids, so a setuid binary launched by the owner is not excused, and shells under
`/bin` or `/usr/bin` are not; and a configured `census_ignore_unreadable` entry
matched on canonical executable path and team id (with bundled default
`[{path = "/usr/bin/login", team_id = "platform", started_before = "root"}]`,
overridable, never listing shells or interpreters) extends these defaults to
every failure class. When an entry sets `started_before`, the process's kernel
start time (`CwdObserver::process_start_time`) must be readable, unchanged across
signing checks, and at least two seconds before the root floor: `"root"` takes
the earliest `Metadata::created()` across all present scoped roots (any absent or
unreadable root fails closed), while an `At` floor supplied through
`CensusPolicyWorkers::with_creation_floor` allows explicit abandonment to use
the removed checkout's registration floor (see run-settlement). `started_before`
gates only the configured entry; it does not tighten the built-in system-image
policy above. Each excusal raises a typed warning naming the pid and path.
Unreadable root identity fails closed: a listed uid cannot be proven foreign to
it, so the root stays `Unknown`. A listed uid the kernel will not reveal, such as
`launchd` (pid 1), cannot be evaluated and is excused only by a configured entry
or a listed uid whose credentials the code can actually read, never by the
listed-uid default. The production configured matcher reads live macOS signing
state; a unit test instead pins that the policy observer forwards its non-empty
configured entries to the matcher it calls.
([exceptions](../runbooks/configuration.md#unreadable-process-census-exceptions)).
Landing and collection require `Free`; the census grants no signal authority.
- Why: a retained cwd or descriptor survives permission changes, so current
  permissions cannot prove absence, and an excusal must not free a root a
  process could still hold. Only an explicit exit signal — never a permission
  denial or a generic read failure — may drop a process from the census.
- Owner: `crates/confinement/src/worktrees/census.rs`,
  `crates/confinement/src/worktrees/census_excusal.rs`, `crates/os/src/sys/pid.rs`

### Settled dwellers are reported, never signalled

`gc` (preview and apply), `hosts doctor` and `worktree doctor` name every
process one bounded census finds inside a terminal lane worktree or settled
attempt directory, with pid, command and whether a cwd, executable image or open
descriptor placed it there. An attempt contributes roots only while its run is
`Terminal` and its custody released, through one shared filter. The three
commands share one census budget and exclude the caller's session and verified
ancestors. A bounded census cut short, or with an incomplete listing, warns that
results may be missing instead of reading as no dwellers, and never refuses the
command; a local report caps its held rows, says how many it omitted and still
passes peer validation. `worktree doctor` keeps unbounded live-writer and
`census_unknown` classification, adding held rows only for terminal worktrees.
- Why: an orphan must be visible without turning a cwd or descriptor hint into
  permission to kill an unrelated process, and a partial census must never look
  clean.
- Owner: `crates/confinement/src/worktrees/census.rs`,
  `crates/confinement/src/worktrees/doctor.rs`, `src/worktrees.rs`,
  `src/gc_support.rs`, `src/hosts.rs`

### Pruning and GC need proof

Pruning proves subsumption or landing from declared retained-ref,
tree-equivalent, integration or forge evidence, and revalidates it at mutation.
Reference deletion needs landed evidence and the expected old OID; worktree-only
retirement preserves the branch, and retained-ref subsumption always chooses it.
One retirement scope names the default branch from the fetched upstream,
`origin/HEAD` or `main`, and every checked-out branch. No GC path retires or
modifies the default branch: the scope protects local and remote ledger records
even when no target was fetched, and a linked worktree checked out on the
default branch is never retired. Excluded branches report as Retained with a
reason instead of dropping out of the preview.
GC keeps anything in doubt: a held writer lock keeps a cache, and foreign,
detached or idle worktree collection needs the declared retention policy and
complete current custody, run and process evidence. Shallow history, conflicted
comparisons, moved tips and unavailable evidence keep the candidate. Removal
previews use the apply checks and never report dirty user data as removable.

A pruning receipt is a locator, not removal authority. When the checkout is
absent and no durable retirement owns the receipt's reference, `provenant gc
--apply` retires the orphaned receipt with cause `missing_retirement_owner` and
custody-unknown retention evidence; it never certifies deletion from path
absence, and existing checkouts are reconsidered under fresh proof.
- Why: GC runs unattended; pruning on a guess deletes the user's work.
- Owner: `crates/confinement/src/worktrees.rs`, `crates/confinement/src/cache.rs`
