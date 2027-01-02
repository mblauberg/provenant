# Command surface

Owner: `crates/cli` (grammar and rendering), `src/` (composition and hooks)
Anchor: `crates/cli/src/lib.rs`, `crates/cli/src/render.rs`,
`crates/cli/src/wait.rs`, `src/hooks.rs`

`provenant help --all` is the reference for commands and flags, and
`provenant config schema --all` for configuration. `crates/cli/src/external_contract.rs`
declares the outward contract and `scripts/generate-reference` renders it; the
[consumer contract](consumer-contract.md) owns the stability tiers. Command
names may change freely, and direct readers of internal state are unsupported.
Repository CI selection, its gate and quarantine are specified in [CI](ci.md).

## Configuration schema completeness

Every setting a registered domain deserialises has field metadata and a
`config/harness-knobs.json` entry. A probe over each domain's serde types names
every declared field, whether or not a value can be built, and a test fails
when the metadata or the registry omits one.

- Why: three independently kept lists drift silently unless each is checked
  against what the runtime accepts.

## Chair hook budget

`domains.hooks.timeout_secs` (default 10) is the one installed timeout for
chair-start, chair-stop and chair-prompt, both for native registrations and for
the chair's own switch settings. Every hook runs under a single local budget of
60% of that value. A hook that reaches the budget warns with `HOOK_BUDGET_OVERRUN`,
records the overrun and its setting source under the state root's
`hooks/diagnostics/failures.jsonl`, and returns before the host timeout. Usage
ingest is never done on the hook path: chair hooks queue a detached
`telemetry ingest --incremental` worker, which resumes durable transcript cursors
and has no time window to rescan. `provenant doctor` (and `provenant hosts doctor`)
shows the installed timeout with its source and every overrun in the last 24 h.

- Why: a slow transcript must not cost the chair a hook, and the operator can see
  both the setting and its effect without reading raw diagnostics.

## Targets

Target verbs share one grammar and resolve only the named graph. Ambiguity is
reported, never resolved by guessing; conflicting manifest settings are refused.
`TargetGrammar` declares each target argument, and its parser must accept and
refuse exactly the values of its declared syntax.

- Why: an action must address the intended work.

## Every name refusal lists close matches

Models, adapters, templates, knobs and graph names share one close-match ranker
(`core::names`). An unknown name refuses with its close matches carried in the
typed error, never in prose alone, and a caller never recomputes them. A name
that differs only by case is folded to lower case and reported with the
`NAME_CASE_FOLDED` warning instead of being refused; no secret value is echoed in
a refusal.

- Why: a person can correct a typo from the error they see, and a name typed
  with capitals is the same name.

## Parsing

Help and version inspection need no project state. Paths keep their native
bytes, and invalid or conflicting arguments are rejected. The catalogue derives
flag relationships and child commands from the parser and declares each
command's configuration domains; every catalogued command resolves to scoped
help carrying that metadata. Clap parse errors never echo a fence token.

`provenant help A B …` walks the command path. Words after a command that
takes positional arguments are its arguments, so `help run implement` shows
`run`'s help. Any other unknown or hidden component is refused, and the error
lists the visible commands at that level; explicit quota maintenance stays
addressable.

- Why: inspection must be safe outside a checkout and paths must not change in
  transit.

## Upgrade verification

`provenant upgrade --verify` builds its smoke fixture in an owner-only scratch
project under the home-relative `domains.smoke.fixture_root` (default
`.local/state/provenant-smoke`; see run-launch.md), never in the system
temporary directory. A peer can only name a
project whose canonical common directory is relative to its own home:
`ProjectLocator` strips `$HOME`, hashes that relative path into a cross-host key
and resolves it against the receiving home. A fixture under `$TMPDIR` is outside
that home, so a remote smoke could never be submitted and refused at its first
node with `peer_project_unprojectable`. Every smoke scratch, including the
`--dry-run` preview, uses the home-relative root, and the host binding is removed
when verification ends. `--host PEER` runs the same graph on the peer and reaches
its reader because the locator names a project the peer can resolve.

- Why: a real remote verification must reach every node on the peer; a scratch
  outside the home can never be projected and fails before submission.

## Build commands

`provenant build` inspects and resets the host's build slots without reading
their files, and `provenant verify` runs a tier through the chair's one
host-owned warm check. Lanes may run targeted builds. A skipped `build maintain` reports why
as a warning, never a failure, and a `build report` row whose affected-package
selection cannot be computed stays unknown.

- Why: the chair's warm check and CI are the only places that compile.

## Console catalogue and peer coverage

Console reads allocate no product state. Peer reads share one deadline and keep
the configured host order; a peer that fails or times out leaves local results
in place and is reported as incomplete coverage, never as complete.

- Why: a partial observation must not hide available work or imply complete
  coverage.

### Graph wait recovery

A graph status refresh is read-only. While a wait observes remote attempts, a
successful reading that confirms terminal remote work re-drives an unsettled
graph through the journal-locked advancement owner. The plain `wait` verb uses
this path too, so it settles a graph whose peer attempt has finished without
waiting for the next host tick or a manual advance. A successful advance also
clears the transport error held from an earlier failed attempt to settle it.
Unavailable remote readings remain pending and are retried within the wait
budget; if the wait ends pending, it reports the last failed reading. A peer
read failure also projects the attempt as unknown in status; that projection
does not erase the failure from wait history.

Graph and forge tasks in `tick` run concurrently, each under its own deadline,
so a slow forge page delays only `forge_events` and a slow graph delays only
`graphs`. Tasks run under a host-configured concurrency cap and hold a
single-flight lease until the worker actually ends: a worker that outlives its
budget reports `over_budget`, and a second tick that finds the lease held
reports `busy` rather than running the task twice. A fairness cursor orders
due subjects with busy or over-budget visits first on the next pass; a subject
that is waiting for a future deadline rests until then, capped at the same
five-minute rest. Each task row reports its wall and thread CPU time in
microseconds, so a pass's cost can be measured. `tick
--task` limits a pass to named tasks; `notice_batch_flush` and `quota_refresh`
are no longer reported.

- Why: terminal remote work must settle as soon as its home endpoint can be
  reached again, without requiring a second wait or a manual advance.

### Nested tree

The tree distinguishes dispatch, continuation and retry relationships, and
reports missing parents, gaps and incomplete usage as observations, not facts
about unseen work.

- Why: nested work must remain visible without inventing edges or totals.

### Board snapshot and cursor contract

A board cursor binds the selection and a high-water ceiling; replay reads
current facts within that ceiling. Damaged ancillary observations cannot hide
valid indexed rows, and missing usage stays distinct from zero.

- Why: an active board must be pageable without inventing observations.

## Results

### One bounded envelope, clipped with a warning

A command emits one terminal envelope whose `status` is the code the process
exits with. A result over the cap is bounded, not refused: the human view keeps
both ends with an omitted-bytes marker and a warning naming the cap, its source
and the repair. A result the owner can page is published once and the envelope
carries a pointer to it, never a truncated object; commands that warn and
proceed keep the result's status. A surface that keeps the refusal contract
instead adds a typed `RESULT_TOO_LARGE` warning naming the private report and
keeps the real outcome; only a report that cannot be written becomes a typed IO
Error envelope and exits 3. A surface
that cannot publish a result carries a bounded marker in `data` (`truncated`,
`omitted_bytes`, `source`, `repair`) with a warning, beside the result's typed
error. Paged reads bind the cursor to the input, terminal text escapes control
sequences, unknown facts stay unknown, and `--json` always preserves the envelope.
The envelope is version 2: it always carries a `warnings` array (empty when the
command raised none). Under `--json` no warning is written to stderr and every
warning is kept as data, repeats included; a JSON envelope never marks a key as
shown. Human mode prints `warning: <message>` and its repair to stderr as each
warning arrives and collapses repeats by key. Only a warning actually shown to a
person marks its per-change key in the state root, so a warning shows once until
its key changes while a later envelope still lists it. The envelope also always carries a
`next` array of suggested commands: each value has an `argv` array of literal
arguments and a `why` sentence stating the reason from the state the owner
holds. The binary edge renders these once for human output through the one
command formatter, after the body in both full and compact views, which omits
`--state-dir` and `--project` when they equal what the caller's environment
resolves by default; JSON keeps the argv arrays so consumers never scrape a
printed line.
- Why: a script branches on the exit code, and an operator must see that output
  was bounded rather than mistake a clipped view for the whole result. A consumer
  must be able to read warnings and next steps without scraping stderr or human
  text, and a copied next command must reach the same store without a default
  state-dir flag.

### Each refusal has a stable code

A refusal carries a stable typed code independent of message wording; the
command catalogue (`provenant help --all`) owns the codes. An output or trace
read outside a project returns `NOT_FOUND` and names running from a checkout or
passing `--project PATH` as the repair.

- Why: consumers can act on a refusal without depending on prose.

### Warnings are typed values

A warning is a typed value: a stable UPPER_SNAKE code from one of the two
declared catalogues, a one-sentence message, a required structured source, and
optional subject and repair.
Library code never writes a warning itself: one function routes each warning to
the innermost thread-local capture on this thread, then to the command's process
sink, then retains it for the caller when neither is installed. A sink guard
restores the previous sink when it is dropped. Codes follow the same
stability rules as refusal codes, so a consumer branches on the code and never
on the prose, and adding a code is additive. A repeated key collapses per
invocation or per change; a per-change key hashes the code, subject and message
and is remembered in the state root. Each code names one event; there are no
catch-all codes, so `CONFIG_MALFORMED` means a configuration file or value was
malformed and nothing else. The const catalogue in
`crates/records/src/warning.rs` declares the library's codes: every const carries
a one-line meaning and the upper-snake test derives its list from those consts.
Policy rule codes are the second catalogue, declared in the compiled policy
table `run/assets/policy.toml` and read by `crates/records/src/policy.rs`; a
violated observational rule warns under its own rule code, carries the layer and
knob that set the rule as its source, and asks to be shown once per change while
every JSON envelope still lists it. Both catalogues follow the same stability rules: a code names one event
for the lifetime of its declaration and adding a code is additive.
- Why: a consumer needs to act on a warning without matching text, and a
  command that returns warnings as data must not also print them.
- Owner: `crates/records/src/warning.rs`, `run/assets/policy.toml`, the binary
  edge that installs the sink

### Run refusals keep their own code at the facade

A run refusal that reaches the CLI or Fabric facade without a richer typed
projection keeps the run's own code (for example `DISK_FLOOR` or `LANE_CAP`) and
pairs it with a repair action in `next`. `confinement_refused` is reserved for a
real confinement boundary with a named resource. `writer_lease_held` is its own
code: locally it names the holding attempt or graph, branch, worktree,
reservation age and liveness, while peer projection keeps only the code and
repair action. A kind-only failure never loses its local diagnostic detail.

- Why: the operator can see and fix the cause instead of chasing an opaque
  confinement refusal.

### Upgrade verify failures name the root cause

A failed `provenant upgrade --verify` reports the smoke graph id, the node that
actually failed, that node's advance code and message, and a next command
`provenant status GRAPH` carrying the same graph id. The cause is read from a
checkpoint envelope in the failing child's report: a dependant marked
`upstream_blocked` whose note begins `blocked by` is not a cause, even when its
envelope is the innermost typed error. The node with a concrete owner or
advance code wins, owner code first. The cause's message is bounded before the
graph, node, code and next command are assembled, so a long checker note cannot
clip the parts the operator needs from the one-line host reason. A report with
no recorded cause keeps the innermost typed code and message. The smoke graph
is ephemeral: its scratch project binding is removed when verification ends,
including on failure, so the next command names the graph recorded in the
report and a live reread requires re-running `provenant upgrade --verify`.
- Why: a blocked dependant names its blocker but not why the blocker failed;
  the operator needs the failing node and the command to inspect its graph.
- Owner: `tools/front-door/src/install_report.rs`, `tools/front-door/src/install.rs`

### Template name errors

An unknown template or flavour names the supplied value and lists the matching
known names. Only validated template identifiers are disclosed; other graph
input errors keep their generic message.

- Why: a mistyped flavour should be repairable from the refusal without exposing
  arbitrary graph input.

### Waits are readers

Waiting observes work; a timeout or cancellation does not stop it. The one
exception is graph terminal-remote recovery below: a successful terminal remote
reading re-drives the journal-locked advance, but the wait never claims a
settlement it has not observed. `wait`
defaults to `--all` (worst final result of every target); `--any` and
`--fail-fast` return early, and output names the mode. A target settles by its
own state, so an older settlement cannot satisfy a wait for new work.

Local graph waiters share one filesystem event source; when it is unavailable
the result says why and rereads at `domains.wait.local_interval_ms`. Peer and
relayed rows use the same paced reread because the relay has no remote
subscription. An unreachable home endpoint is one pending observation, not a
failed wait: a graph wait keeps rereading remote attempts until its budget ends
or a later reading succeeds. A successful reading clears the earlier failure;
when the budget ends still pending, the wait names the last failed reading
rather than the first one held when it began. A successful reading of a finished
remote lane also clears the transport error held from an earlier failed advance,
so status shows the lane's settled state. Every blocking forge operation inside a wait shares one request
context (the wait's absolute deadline, capped per read by
`domains.wait.pr_read_timeout_seconds`, and its cancellation), and a wait that
settles cancels the forge transport of its other targets. Wait event lines,
including `--follow` transitions and their digest lines, stay bounded to
`SUMMARY_ROW_BYTES` with a clip marker: a wait is a stream of observations, not
a detail view, even though `status NAME --full` prints whole rows.

A live attempt past its configured silence threshold ends a wait
with the `stalled` outcome and exit code 6. Each target's `settle` field is
`stalled` and its line names the last-event time; the work is still running, so
a stalled outcome never claims settlement and its next step points at `status`.
A timeout still reports `wait timed out; the work continues`.

Wait settings resolve in one place for every waiter. Configuration a waiter
cannot use warns and leaves the compiled defaults in force, and reports name
each setting with its source. Budgets clamp to `domains.wait.max_timeout_seconds`
with one warning, and a larger request stays a blocking wait. `wait --pr --until
complete` and `--until merged` share their own budget (`domains.wait.pr_complete_timeout_seconds`) apart
from `domains.wait.timeout_seconds`; the landing gate and graph waits use
`domains.pr.land.gate.timeout_seconds` and
`domains.fabric.graph.launch_wait_seconds`. With `--json`, wait emits JSONL events
then a terminal envelope, and a lane wait that names no targets waits on the
lane's children through the owner relay.

- Why: a wait must not outlive its budget in a transport it can no longer
  interrupt, and one setting must not fail three different ways.

### Status selection

Status lists all active graph work and counts omitted settled work by outcome;
unreadable graphs are counted together, with details available through `--all`.
The default overview reads each checkpoint's compact published summary before
opening detail for active or possibly live work. A summary is part of the same
atomic publication as its checkpoint; overview counts for settled summaries do
not validate the detail or referenced text. Active rows, `--all`, targeted
status, output and result reads validate detail. Checkpoints without summaries
are counted as unindexed, with active work still shown, and remain accessible
by name and through `--all`. If the
invocation deadline cuts off the scan, `STATUS_LISTING_PARTIAL` marks its counts
as partial.
A session inventory stream accepts a `--limit` from 1 to 100 and reports a
usage error before opening the store for other values; `--cursor` continues it.
A settled
graph with a live attempt is still listed. The headline leads with the live-lane
count (`live_lanes` in JSON). One state vocabulary serves the summary, rows and
`status NAME`: a live attempt is `running`, work waiting for admission or launch
is `pending`, and a non-live writer keeps its presence label. Human and
structured output share the selection. A live attempt always represents its
node; otherwise the newest attempt that produced a result represents it, so a
later preparation refusal that never launched cannot hide an earlier
successful attempt, its result path or its summary. The refusal stays visible
in the full rows and its own operation outcome. One bounded set of host-wide
evidence — run store, admission holders, worktree index and process census —
serves every listed graph, so a `--full` page never repeats those scans per graph.
The admission summary reuses that holder reading, and the process census is
taken only when local attempt evidence needs it.

`status NAME` resolves the name in the caller's project first. On a miss it
searches the state root's other registered projects: one match is read through
the owning project's identity and reported with a `CROSS_PROJECT_TARGET_FOUND`
warning naming that project; several matches refuse with `AMBIGUOUS_TARGET`
listing every project instead of guessing one. Inside a lane the relay's project
and chair-session read scope still applies
([fabric](fabric.md#lane-graph-read-scope)).

- Why: a graph in another registered project stays reachable without the caller
  having to know which project owns it, and an ambiguous name is never resolved
  by guessing.

`status --mine` reads active custody across projects (or one `--project`),
including attempts nested under the current chair and unattended items open to
adoption. `status --adoptable` lists only the unattended items open to adoption.
Settled custody leaves the view. The session-start digest reads this view
instead of extracting PRs from prose: it names only custody this chair holds in
the hook's project, and collapses unattended and other projects' rows into one
`Unattended: N (M this project) — provenant status --adoptable` line. Set
`session.digest.scope = all` under `[knobs]` to list the chair's custody across
projects again; the effective scope and its layer appear in that line.

Writer presence is `live`, `unattended`, `settling` or `unknown`. `running` shows
only while the recorded guardian or provider identity is present. A changed boot
proves the old process tree is gone; same-boot absence, a reused PID, an
unobservable host, incomplete evidence and unreachable peers stay `unknown`,
because a child may have forked into another session and been reparented. A
reachable peer supplies its own observed presence with the relayed status, so
its attempt reports `running` on the launching host without that host reading
the peer's process table; a reconcile hint for a peer-owned attempt names the
peer's graph target and the host where it resolves. Status
never mutates or schedules recovery; unattended and settling rows name the scoped
`provenant reconcile` action, which rechecks custody before settlement. A
settling row also names PIDs and the custody writer-lock path observed at the
guardian's cleanup deadline, when that observation was published; a resource
found only through its open descriptor is labelled ownership unproven, because
an observed path is not proof of ownership. Other locks and unrecorded detached
processes may not be observed, including when no exit was published. `provenant reconcile <lane>` ends only the
survivors the attempt proved and leaves unproven holders for the owner to close.

`status NAME --full` gives each unsettled attempt its newest event time and
names the source (`output`, `started` or `queued`), so old output is not mistaken
for a heartbeat. `status --json` also carries `stalled: true` when a live
attempt's last output, or its start if no output has arrived, is older than
`providers.<id>.stall_after_seconds`; the queued fallback never sets it. The
chair's digest prints `stalled last_event=<time>` beside the same attempt. The threshold and its layer appear under the row's recorded limits and
in `run --explain`. `child_command` is set only for a command that went through the
admission shim, and a lane waiting on a heavy-job lock reports the command it
waits to run. The attempt directory and child command stay host-local and never
cross a peer boundary. `--full` prints each status row whole, including a long
refusal reason naming its path; the default summary bounds each row to
`SUMMARY_ROW_BYTES` with a clip marker, keeping the reason's leading clause (the
text before the first `;`) inside that bound.

`status` and `worktree list` report `stranded work` (`stranded_work` in
`status --json`): a worktree with uncommitted edits or an interrupted Git
operation and no live holder, with the `run implement --worktree` command that
adopts it. A clean worktree, one with a live lane and one whose holder cannot be
determined are not stranded. The section is advisory and never refuses a command
or signals a process. The graph overview allots 200 ms to this survey;
targeted status allots two seconds to the checkout behind a repair hint.
A survey that runs out of time reports the rows it read and warns
`STRANDED_WORK_PARTIAL`.

`adopt`, `release` and `fabric claim` share one subject spelling. Run launch,
worktree creation, PR binding and landing, and cloud launch take custody
automatically and settlement releases it. A custody failure after a successful
external action warns and can be retried by adoption.

- Why: a chair acting on a listing must see work still running.

### Run explain reports peer placement

`run --explain` resolves each node's declared host with the same placement rule
that admits a launch: `local`, `localhost` and this host's id are local, a
configured peer is remote, and an unknown host is refused. A writer placed on a
peer carries only a branch and a base ref, so its `source_admission` row names
the peer (`host`), the worktree that peer will provision from that branch
(`path`) and `pending_registration`; credential admission stays `pending_route`.
No caller checkout path is resolved or admitted for that writer, and the
explanation is not refused for the caller's state root. Local writers keep their
existing admission check and row shape.

`upgrade --verify --dry-run` builds the `run smoke --explain` preview from the
same argument builder as the real verify, including the writer's branch and
base. A preview that named no base would resolve the writer's identity from the
caller checkout and report a refusal the launch itself does not produce.

- Why: an explanation of a peer launch must describe the peer's writer, not the
  caller's checkout, and a dry run must show the writer placement it would run.
- Owner: `tools/front-door/src/fabric/interface.rs`, `tools/front-door/src/install.rs`

### Output references and bounded tails

`result NAME[/NODE[#N]]` reads current lane evidence in one call, and for a
review node projects the settled `verdict` and typed `findings[]` through the
projection `status` and `wait` read, not by parsing the result artifact again.
The human `--full` view prints each finding's severity, location (`file:line`
when present), summary and suggested fix from those same typed fields, with no
placeholder for a missing location or fix. Each field is terminal-safe: control,
format and bidi characters are stripped before it is bounded, so one finding
cannot forge or reorder human lines. The compact view keeps a severity count.
Missing or unavailable evidence is not proof of a check.

`output GRAPH` reads the newest settled attempt of a graph's one non-composite
top-level node. A composite root returns its declared bounded result and typed
exports without inventing an attempt identity, `output GRAPH/NODE` selects a
composite explicitly, and a bare graph with several top-level nodes is
ambiguous and lists them. Offsets and limits count bytes; a page that splits a
UTF-8 character returns lossless base64 and advances by the bytes returned.
The default view shows a bounded page, keeping its opening and tail and naming any omitted middle.
A result may span pages or exceed that view. `output TARGET --final --to FILE` collects the complete
sealed lane result into FILE, including its final message and handoff, checking page identity as it
reads. It replaces FILE and reports the written byte count; it requires a settled lane attempt.
`--full` prints the selected page with host facts.
`--tail N` bounds the last N bytes; `--tail-lines N` bounds the last N lines and
is clamped to the shared line bound in every reader, including peer, composite
and event reads. A non-applicable header is omitted, never printed as
unavailable, and when stdout is not a TTY human output carries no ANSI escapes.
A settled lane that already carries a result, including a failed lane, is not
followed by the graph's failure rows, even if a sibling is unfinished: stale
attempt status, including unreadable records, belongs to a reader of unfinished
work, not to the lane's answer. `output` and `steer` resolve the same numbered
attempt, and a clamped tail
reports its effective bound in `tail` for bytes or `tail_lines` for lines, with
`tail_clamped` indicating whether the requested line count was reduced.

- Why: a reader must be able to inspect the intended attempt safely.

### Settled attempt provenance receipts

A receipt identifies a settled local attempt and reports only supported route
and reviewer attribution. Every receipt names the adapter, model, family,
effort, `effort_source`, `resolved_from` and role, for both writer and reviewer
lanes and for every adapter. Family for both the applied model and observed
reviewer comes from the effective routing catalogue at output time, including
discovery and host and project overlays;
an effort is the applied value, or the value and source recorded when an adapter
dropped or defaulted it. A requested effort alone is not evidence of the
applied effort; without recorded applied or warning evidence, both effort and
its source are `unknown`. `resolved_from` names
the recorded launch decision (an explicit pin, a pool, a named route, a
fallback or a continuation), so dispatched lanes do not collapse to "unknown".
Ambiguous, running or peer-owned targets are refused; missing evidence stays
unknown with its source.

- Why: provenance must not mistake a writer for a reviewer or infer a route.

## Guards

### Merge guard

Landing verifies and merges the same head, and refuses changed heads or
incomplete required check evidence. A refused merge keeps the unified
`LAND_REFUSED` code with a typed `cause` (`HEAD_MOVED`, `MERGE_NOT_ALLOWED`,
`PR_DRAFT`) and a non-empty `repair`, so callers branch on the cause, not the
message.

- Why: a merge must land the head that CI verified.

### Landing adds no merge authority

Approval must cover the exact head and come from an authorised independent
source or an explicit owner override. Approval evidence is the union of the
configured sources; a new passing review on the pinned head cannot invalidate an
existing forge approval, and losing all current approvals still excludes the
member. Carried approval (`domains.pr.land.approval_carry`) survives a `pr sync`
merge only when the resulting tree equals Git's merge tree, and a formatter
carry only when formatting both heads gives the same tree; any other tree
change is refused, naming both heads and the changed paths. Graph landing uses
the same policy. The publication lock fences landing identity, generation and
snapshot revision before dispatch, so a superseded generation cannot publish,
including during recovery.

Admin publication does not move authority to land: it only lets land exercise
the owner's own admin authority, and only when the owner grants it in the
**host** layer with `domains.pr.land.admin_publication =
"when_review_unavailable"`. A grant from any other layer warns
`SETTING_LAYER_IGNORED` with its source and is ignored. After land's gate
passed — green CI on the exact candidate plus independent review evidence — a
405 whose cause is a review requirement the owner cannot satisfy is retried
through the admin API `gh pr merge --admin` uses. Red CI, a missing review
receipt and every other 405 cause are never bypassed; the receipt records the
grant and its source.

Repository, host, project, target-rule, risk-tier and invocation settings
resolve into one saved plan with sources (`land --explain --json`). An
unavailable execution returns its landing record ID and typed alternatives and
never silently selects another strategy. An explicit `poll_seconds` or
`land --poll` fixes the wait cadence even when it equals the bundled default;
source provenance decides, not the value.

The effective `PortTable.land` declaration alone selects the publication
backend. `none` returns typed unavailability before publication effects.
`command` receives the pending intent as JSON on stdin; exit 0 attests the
candidate landed, the declared `unknown_exit_code`, timeouts and signals are
unknown, and other exits refuse. An unknown outcome is observed through
candidate ancestry and exact-head forge evidence, never replayed or replaced by
a builtin publisher while it stays uncertain.

Cleanup after merge preserves moved branches, dirty worktrees and work not
proven merged, and reports incomplete cleanup.

- Why: routine landing must not widen approval or delete unmerged work.

`pr sync` merges each PR's base into its branch worktree and pushes. A conflict
is aborted and the worktree left clean; an `implement` repair lane is launched
unless `--no-lane`.

### Pull request bodies come from receipts

Pull request creation derives its claims from the settled attempt and delivery
receipt, and states absent evidence rather than inventing it.

- Why: a hand-built body can claim a head or route the receipts do not support.

### Shell commands use confinement

The hook validates its event envelope but does not decide authority from shell
syntax. The [hard boundaries](../adr/0035-three-hard-boundaries-and-flexible-everything-else.md)
are enforced by the [permission policy](supervisor.md#permission-policy).

- Why: shell syntax rules cannot enforce those boundaries.

### Pre-push refuses data loss

The pre-push guard protects shared default-branch history. Conflict markers warn by default;
`lanes.history.conflict_markers = "refuse"` makes them a configured stop, and `off` suppresses
the warning. A non-fast-forward rewrite of the default branch is the owner gate
`lanes.history.default_branch_rewrite`: `refuse` by default, and `allow` only from the owner's
host configuration.

- Why: shared history must not be deleted or rewritten accidentally.

### Worktree hooks respect ownership

Worktree hooks act through the worktree owner and cannot remove a worktree they
did not create or override the owner's refusal.

- Why: a hook must not widen removal authority.

### Checks report, never repair

Checks report findings and unavailable evidence without repairing the subject.
Release checks inspect the artifact to be distributed as well as Git evidence.

- Why: an inspection must not change its subject or certify an uninspected
  artifact.

### Check config reports warm-target provenance

`check config` names the layer that set `build.target` when a layer other than
the builtin changed the target identity, and warns when the toolchain recorded in
a warm slot differs from the checkout's `rust-toolchain.toml` pin. These are
findings: the check never rewarms a target or edits a slot record.

- Why: a warm cache built by a different toolchain or worktree is cold or
  stale, and the source of that decision must be visible without building.
- Owner: `tools/front-door/src/checks.rs`

### Check install uses recorded roots

`check install` builds its targets from the roots recorded in the install
receipt, including the state root named by the installed release tree. A
caller whose `HOME` is a lane account directory therefore checks the host
installation and reports no findings when it is healthy.

- Why: a lane's private `HOME` must not make a healthy host install look broken.
- Owner: `tools/front-door/src/checks.rs`, `tools/front-door/crates/config/src/managed.rs`, `tools/front-door/crates/cli/src/check/mod.rs`

### Release symlinks

A release symlink is portable only when its relative target stays inside the
repository and names a tracked regular file in the same tree. Absolute,
escaping, malformed, missing or untracked targets, and links to another symlink,
remain findings. Git targets resolve from each tree's entries, and current
worktree links are read without following them through the host filesystem.

- Why: every published link must have one inspectable target in the tree being
  checked, independent of host files or link-chain behaviour.
- Owner: `crates/cli/src/check/release.rs`

## CI observations

One reader owns check state for a pull request or a candidate:
`src/pr/observer.rs`. It reads the forge through the resolved `ci_observation`
port (the GitHub App token path when a command adapter is configured) behind
one shared cache and rate-limit hold-off, and it owns the bounded wait,
cadence and sourced retry family. `wait --pr`, `pr status`, the landing
gate's `await_pr_ci`, `ci failures` and review-subject selection call that one
reader instead of running `gh` themselves, so concurrent waiters share one
forge read per poll. The host poller still appends PR observations to the
event journal for `events`, but no waiter reads check state back from it:
`wait --pr` polls the observer directly, so a journal gap can no longer stall
a wait silently. Retry and backoff values are one
sourced family (`ci.retry.*`), registered in `config/harness-knobs.json` and
set with `provenant config set` or under `[knobs]`, so a pause names the layer
and place that set it.

`pr status` reports each pull request's head, check rollup and failed check
names from one batched GraphQL read when available, and falls back between
GraphQL and REST when either is unavailable or rate limited. A wait's
conditional observation reports `review=unknown` because the REST response has no
review decision; CI settlement alone decides the verdict.

Contexts declared as review gates in the `ci_observation` port are excluded
from observed CI and from required-check evaluation, even when branch policy
also lists the same context. Wait, status and landing therefore share one
completion result for that overlap. Batched status rows and the single-row
GraphQL fallback apply the same declared gate contexts as REST status rows.

Review-subject selection reads the same observer. When its REST core quota is
spent, a batched GraphQL row with valid base and head subject fields and a usable
PR URL serves the launch even if its check rollup is truncated; rollup completeness
does not determine subject completeness. A fresh cached row missing or invalidating
those fields is refreshed through GraphQL before refusing. When the required subject
fields are unavailable, the refusal is typed `FORGE_QUOTA_EXHAUSTED` with a
transient retry time, and its `next:` names that reset. It is never rendered as
invalid input, because the caller supplied no bad field, and a peer refusing
this way is retried rather than settled as a verdict. (#3986)

### Integration batch membership

`pr status` infers integration batches from bounded Git history: a member whose
head is contained in an open batch pull request's head, or in the local `land/`
candidate branch that `land --target` gates, reads `in batch #M (head merged); own
CI superseded` with the batch's CI state, and its cancelled checks are not
failures. A member whose head moved after batching is flagged `head moved since
batching`. `pr status M` on a batch lists its members and attributes each changed
file to the member whose commit last touched it. Membership is a report from
observed history: it adds no refusal and changes no landing decision.

- Why: a cancelled member run must not hide the batch CI that superseded it, and
  a review finding on the batch must be assignable to a member.

`wait --pr NUMBER` is the one way to block on a pull request. A failed check
settles it at once; `--until complete` waits for every observed check and every
active Actions run of the head. A merged pull request settles successfully and a
closed unmerged pull request settles unsuccessfully before pending checks are
considered. An open pull request with no observed CI checks remains pending; an
empty check list is not a passing result. A head with no Actions run yet cannot
settle a wait, because a push's workflows start after the push: a reading that would
settle stays pending for `domains.wait.actions_grace_seconds`, though a failure
still settles a default wait at once. `--head SHA` pins the wait to one head:
until GitHub reports that SHA the reading stays pending, so a push's predecessor
never produces a verdict. Without `--head`, when the local tip differs from
GitHub's head, the wait warns and watches the local tip. The wait pins one subject
at admission and reports it (with `origin`, `policy` and `policy_source`) in JSON.
`domains.wait.pr_head_policy` (default `pinned`, overridable per project and by
`wait --pr-head-policy`, which requires `--pr` and conflicts with `--head`)
decides what happens when that head moves: `pinned` settles `Unsuccessful` with
cause `pr_head_moved` naming both heads and the rerun command; `follow_latest`
re-pins and warns `PR_HEAD_FOLLOWED`, recording the old head in `followed_from`.
`--head` always pins. `domains.wait.pr_head_source` chooses the forge head
(`forge`), the local branch tip (`local`, warning and using the forge when no
local branch exists) or today's `auto` preference. When no forge head is known at
admission the wait warns `PR_HEAD_UNPINNED` and pins its first successful sample;
`domains.wait.pr_head_unpinned` can instead refuse with cause `head_unpinned`.
The last line of output names every target's settle state (`settled ok`, `failed`,
`needs input` or `still running at timeout`) and the one next command; the
observation method shows only under `--full` and in JSON.

`--until merged` asks about the pull request, not a head: each poll is one fresh
read of it, with no checks and no pinned subject. Merged settles successfully and
closed unmerged unsuccessfully. HTTP 401 or 404, a 403 that is not a rate limit,
or a different GitHub pull request id at the number also settles unsuccessfully,
naming the cause. Transport errors, server errors and rate limits stay pending,
and a timeout shows the last cause. The result names `state`, `head` and, once
merged, `merge_commit`, so the caller can check what landed. It takes no `--head`
or `--pr-head-policy`. The repository is looked up once; if that fails the
command ends before polling, with the cause and any rate-limit reset.

- Why: a push just before a merge must not decide whether the merge happened.

A timed-out wait suggests the command that resumes it, with `--pr`, `--until`,
`--head` and `--pr-head-policy`; a settled pull request wait suggests `pr status`.
Every command a wait suggests carries the `--project` and `--state-dir` it was given.

A head does not settle on whichever checks happen to exist. `wait --pr` reads
the base branch's required-check policy through the same CI observer as the
head's checks, and stays pending until every required check has been created
and concluded on that head: passed, or concluded skipped or neutral as the
forge treats it, with at least one check passing. A readable policy with no
required checks completes the same way on the observed checks. A pending
selector job, a required check that has not been created, an unreadable
policy, or a head with no check reported at all means wait; a failed required
check settles a failure. An unreadable policy still reports the observed
checks and warns `PR_OBSERVATION_UNAVAILABLE`, so a stalled policy read is
visible instead of looking like no CI ran. The names come from branch
protection and rulesets, so a change to the required set needs no code change.
An unsuccessful wait names the
failed check in its output rather than returning exit 1 without a reason.

`ci failures pr NUMBER` and `ci failures run ID` read each ended job's log from
the Actions jobs endpoint, so evidence is available when that job ends, not when
the slowest job does. An aggregate gate whose only bad inputs were cancelled is
a cancellation, never a failed job; when its inputs cannot be resolved it is a
failure with uncertain cause. A failure in a file the pull request did not touch
carries `possibly unrelated: PATH untouched by this PR`, and an unreadable file
list suppresses that advisory. A rerun is suggested, never executed, and an
unreadable log is reported as unreadable evidence, never as zero failures.
`pr status` and `wait --pr` carry the same digest.

### Wait/pr causes

A `wait --pr` reading of a head with no reported checks names why before it
suggests an action. The observer reads `mergeable` and `mergeStateStatus` from
the PR resource first and rereads an UNKNOWN mergeability a bounded number of
times (the sourced `ci.retry.mergeable_attempts` setting, default 3, registered
in `config/harness-knobs.json` and resolved in `src/pr/observer/retry.rs`)
before choosing:

- `merge_conflict`: GitHub reports the head as conflicting. It starts no
  `pull_request` workflows for a conflicting head, so the next step is to merge
  the base into the branch and push, not to start CI.
- `not_scheduled`: the head is mergeable, or mergeability stayed UNKNOWN. The
  next step is to check the workflow triggers or push an empty commit.

The cause and next step appear in the `wait` reading line and in `pr status`.
They are hints, not a settlement: a conflicting head stays pending until it is
merged with its base and its checks run.

- Owner: `src/pr/observer.rs`, `src/pr/status.rs`, `src/pr/status/batch.rs`, `src/status_wait.rs`, `src/ci.rs`
- Why: a chair needs actionable CI evidence without mistaking missing
  observations for success, and without blaming workflow triggers for a merge
  conflict.
