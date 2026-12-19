# Fabric

Owner: `crates/fabric-store` (SQLite), `crates/fabric-runtime` (identity,
coordination, lane relay, peers, graphs, Git transport)
Anchor: `crates/fabric-store/src/db.rs`, `crates/fabric-runtime/src/graph.rs`,
`crates/fabric-runtime/src/relay/mod.rs`

Fabric is the daemonless coordination layer for one user's agents and hosts. It
grants no authority to install, land or run a provider, and keeps no second run
status ([run](run.md)). ADRs
[0020](../adr/0020-retire-the-daemon-fabric.md),
[0021](../adr/0021-configured-workspace-dispatch-boundaries.md),
[0026](../adr/0026-federate-fabric-across-own-hosts-over-ssh.md) and
[0039](../adr/0039-graph-of-templates.md) record the decisions; the
[peer host runbook](../runbooks/fabric-hosts.md) and `provenant help --all` own
use, flags and limits. Paths are relative to `tools/front-door/`.

## Identity and store

Chair custody and session checkpoints derive the actor through the same
harness-aware Fabric identity; when `PROVENANT_SESSION_ID` is unset, custody uses
the actor's saved session if one exists.

### Projects never merge by guess

`ProjectId` derives from the host and canonical Git common directory, so linked
worktrees share it; the cross-host key is home-relative and verified at each
peer. No scan or URL heuristic joins projects.
- Why: two checkouts must never share coordination state by accident.

### Lane store isolation

Lanes open the database read-only and no lane profile grants writes to it, its
companions or Fabric locks. A lane reaches the host only through its own
attempt-bound socket, where the host, not the request, fixes the sender; a
caller-supplied sender is rejected. `fabric mail send` uses that relay inside a
lane, and other CLI coordination mutations refuse.
- Why: a lane must not forge records that the host or another agent trusts.
- Owner: `crates/fabric-runtime/src/relay/host.rs`, `crates/fabric-store/src/db.rs`

### Private, versioned, atomic store

Coordination and the host custody ledger use private SQLite databases. Symlinked
or shared components and a different SQLite format major are refused before any
mutation, and config may lower limits but never raise them. A mutation and its
event commit together, and no transaction stays open across waits, spawns, Git or
SSH. A retried operation ID returns its stored receipt; the same ID with a
different digest conflicts. Same-major schema steps follow the
[SQLite store rule](state.md#sqlite-stores).
- Why: a swapped database could forge fences, and agents retry after timeouts.

### Custody and cursors

Fabric claims and graph chair identity share one host-owned custody ledger.
Subject kinds are declared once in `records::custody::SubjectKind`. A record keeps
its holder (chair, or attempt nested under a chair), project, origin, state
(active, landed, retired, released), last activity, related artefacts and
dispatch provenance.

Worktree custody identifies an immutable checkout incarnation: the canonical path
association plus a generation published once in the checkout's private Git
directory. Creation, launch and retirement share it, recreating a removed path
allocates a new generation, retired subjects stay immutable and previews create
no identity. `LandedEvidence` names its predicate (subsumed or landed) and proof
source. The custody-owned `RetirementRecord` pins the endpoint-qualified
reference generation, expected commit, authority and initial proof; replay keeps
that intent and records freshly validated proof on each completed step. Under a
landing-based intent a worktree may complete when its tip is subsumed or landed,
reference deletion needs landed proof, and explicit discard is a distinct
authority that never claims landing and pins the archive ID and exact tip.
Worktree-only retirement leaves the reference and its custody. Every worktree
removal first proves a surviving ref retains its tip or durably records a
preservation ref; detached HEAD metadata alone is not preservation. The pending
retirement index covers every unfinished record and clears only when all steps
complete; one lifecycle replay owner resumes steps with fresh evidence, and a
missing checkout does not seal a receipt while reference deletion is pending.
Changed identity or unavailable evidence leaves retirement retryable. Retention
and evidence owners decide eligibility; state alone never authorises deletion.

Claims never expire, lock or refuse overlapping advisory ownership: acquiring
another holder's item warns, records the previous holder in the same transaction
and proceeds. Gone holders leave unattended items for adoption, unknown native
presence stays unknown, and run writer leases still own worktree custody.
`fabric claim verify SUBJECT` adds `holder_state` for the attempt the claim names, read on this host,
because a settled attempt stays the recorded holder until another takes over. A running attempt
reports its [observed presence](supervisor.md): `live`, `settling` or `unattended`. Any other attempt
reports its recorded state, and one that cannot be read or observed is `unknown`. On `branch:NAME`
only `live` shows a writer at work, whichever session launched it. No value shows that a branch is
free: a claim names only its latest holder, a writer on a detached head or one that changed branch has no claim there, and run writer leases alone
own worktree custody.
Cursors advance monotonically; an unreachable peer is Unknown.
- Why: unattended work must stay discoverable without making advisory custody
  another admission boundary.
- Owner: `crates/records/src/custody.rs`, `crates/fabric-store/src/claims.rs`,
  `crates/config/src/gc.rs`

### Chair bindings follow graph names

The host chair index reads graph subjects in the custody ledger, keyed by project
and graph name. A graph's first launch seals its dispatch provenance and every
later attempt resolves it. Direct host launch observes the chair when its request
names none, without rewriting the request. An explicit chair change or adoption
warns, records the previous holder and changes only advisory custody. Child
graphs inherit their parent's chair; an unknown parent stays unbound.
- Why: every node in a graph resolves the same dispatching chair without a second
  identity mapping.
- Owner: `crates/fabric-store/src/chairs.rs`, `crates/fabric-runtime/src/chairs.rs`

### Lane graph read scope

A lane reads `status`, `output` and `trace` from its own graph and from any
other graph in the same project whose chair session equals its own. The chair
session is sealed on each graph's custody record at submission; the lane read
path compares those records, with no launch flag or per-graph grant. Steer,
stop and retry remain confined to the calling graph. A graph from another
chair session or another project is `not_found`.
- Why: a repair lane needs the chair's full review output, but an unrelated
  session must stay invisible and no write may cross a graph boundary.
- Owner: `crates/cli/src/fabric/graph_relay.rs`,
  `crates/fabric-runtime/src/coordination/facade.rs`

## Control messages

Every lane control (`steer`, `chair message`) goes through one service and one
peer control frame; a new control extends them and adds no parallel path
([ADR 0043](../adr/0043-retire-the-human-inbox.md)). The service records each
operation once in the coordination operations ledger under the tag `control_v1`:
a repeat with the same operation ID and input returns the first receipt, and
changed input under that ID conflicts. A peer's attempts are steered on that peer;
an unavailable owner is reported, never mirrored. Guidance grants no authority.
Usage is in [lane lifecycle](../runbooks/lane-lifecycle.md#steering).
- Why: a retried or replayed control must not reach a lane twice, and one path
  gives every control the same ownership and replay rules.
- Owner: `crates/fabric-runtime/src/control.rs`

## CLI and relay surfaces

Relay input is a strict tagged enum with no coercion, validated before side
effects, and the relay carries coordination only. A queued relay caller must still
be present with budget left before any effect, so a timed-out call cannot commit.
The CLI and the relay render one typed category per error. A lane-side graph
call is sent only after the kernel-supplied relay peer is proved to be the
caller's live guardian ancestor. The proof follows the kernel-reported parent
chain with exact current identities and rechecks each child identity and parent
PID while walking; process start timestamps do not determine ancestry. A scoped
or host-wide census is neither required nor consulted, so an inconclusive or
unavailable census cannot present a healthy relay as replaced. On macOS, when
libproc cannot inspect an ancestor across a sandbox boundary, the observer uses
checked kernel sysctl process metadata and revalidates the identity and parent
link; inaccessible or inconsistent metadata still refuses the call. Settlement reactions (graph advance, chair notice,
chair log) run once in effect, and notices never instruct.
- Why: a lenient parser turns a typo into another request, and a lost lane must
  never commit after its deadline.
- Owner: `crates/fabric-runtime/src/relay/`,
  `crates/fabric-runtime/src/coordination/facade.rs`

## Bounded graphs and route fallback

Policy has three operation scopes. Graph-wide replay validation and expansion use
current host then project policy; node decisions add that node's dispatch overlay;
attempt resume, settlement, publication and recovery resolve current host and
project policy and apply the request's sealed dispatch overrides and project key.
Host-only operations without a project use host policy.

The runtime admits a template, document or planner fragment only after checking
schema capability, structural limits, the fully expanded plan, the checkpoint
envelope and selected outputs. A launch retry without a wall clock leaves the
prior checkpoint. Launch and read waits and writer provisioning have independent
sourced allowances (`domains.fabric.graph.launch_wait_seconds`,
`domains.fabric.graph.writer_provision_seconds`). A launch that contends for a
writer's custody waits on the provisioning allowance, not the shorter reader
wait: a concurrent launch holds its per-worktree writer guard across the whole
worktree add and post-create setup, so the wait must cover one full provisioning
(default 120 s, matching the writer mutation budget). A writer lease with a
matching durable stop intent or in its settling phase is the same kind of
progress: `provenant stop` returns once the cancel is acknowledged, before the guardian publishes the terminal record
and drops `writer.lock`, so a relaunch in that window waits for the release on
the store lock budget and on the provisioning allowance rather than refusing a
just-stopped worktree. A live holder is not that case: it still refuses on the
first probe so another lane's uncommitted work is never adopted. Only after
those bounded waits expire does the node settle `blocked` with the contention
cause, the lock holder when the worktree owner record or writer reservation
names one, and a `provenant retry` remedy. Writer-custody contention proves the
launch never reached the host; the disposition records that fact on the attempt
from the typed error. The retry gate reads that recorded fact together with the
shared pre-host classifier, and the blocked remedy reads the recorded fact,
rather than guessing from owner codes (a generic `busy` also covers
post-acceptance lock timeouts, which may have a live guardian). An occupied concurrency
threshold warns and proceeds unless its declared policy refuses; writer custody
remains a Git boundary. A launch blocked this way is settled for `retry`, which
starts the next attempt on the same recorded worktree.
- Why: a graph that starts must be able to finish within its bounds.
- Owner: `crates/fabric-runtime/src/graph.rs`

Graph status reports the exact settled cause on each attempt as `attempts[].cause`, copied from the
run fact when the attempt is recorded and absent when no cause was settled; `next_step` still keys on
the sealed stop cause. Default next steps may be set at the host and project layers under
`domains.fabric.graph.on_stop.<stop_cause>` and `projects.{project}.on_stop.<stop_cause>`, resolved
once at graph admission because graphs are pinned. A template's or node's own `on_stop` stays above
those defaults, and setting a pinned cause warns `ON_STOP_PINNED_IGNORED` with its source.
`declared_stop` and `stopped_no_work` are display codes keyed by the projected outcome: no-work
needs a known, unchanged head, and without an override its default follows `stopped_early`.
- Why: status and follow-up need one typed cause without re-reading the run store, and a pinned
  graph must not change meaning when host policy changes later.

### One model spelling per route

A route carries one spelling of its model: the full catalogue id
`ADAPTER/ID`, such as `opencode/opencode/deepseek-v4.1-flash-free`. The host
entry point that holds the effective catalogue decides that spelling once:
submit, run edit/patch (in patch preparation, before a candidate is built) and
tier lowering from configuration. The canonicaliser is pure and idempotent: a
declared id that already names the route's adapter is final and returned
byte-for-byte (warning with `ROUTE_MODEL_NOT_CATALOGUED` when the effective
catalogue does not know it), never prefixed again. The exception is a
namespaced adapter (such as `opencode`) whose model segment has no `/`, e.g.
`opencode/glm`: that is a short `PROVIDER/NAME` form and resolves by catalogue
match, a single unique namespaced candidate, or an adapter-prefixed spelling
with that warning. A bare name or a short `NAMESPACE/NAME` resolves the same
way. Applying it to a stored id again changes nothing. Plan fallbacks and
patch-added or replaced nodes are canonicalised on that same pass; exact-model
tiers and batch items emit the full id at production. Admission reads the stored
ids verbatim and never rewrites them, so launch, retry, advance and relay leave
the spelling alone.
Nothing downstream splits, prefixes or re-derives the stored id: preparation,
successor deduplication and prior-model exclusions parse it directly. This is
what lets a batch route match `run implement --model` and a declared route
equal to a ladder hand-off appear once among successors.
`run --explain` reports a `node_routes` row for each launchable node with the
effective adapter, model and effort and the source of each (`node field`,
`policy`, `pool` or `default`). An exact node field or a configured named route
resolves to one spelling; a pool is shown as candidate entries without
drawing a pick, because the weighted selection, account and credential decision
remain launch-only. The row's `selection` names that boundary, so pool routing
can be checked before launch. Each pool candidate includes its model, adapter,
effective effort and the source of each value; a node-level effort applies to
every candidate. Structural and host-managed nodes (gates, loops, composites, decisions, land,
hygiene and publish) have no route row. A model route reports its declared
adapter even when its model cannot be canonicalised. Model-less adapter routes report their provider in `adapter`
and preserve the configured entry separately as `route_name`.
- Why: a model id may itself contain `/`, so re-parsing a stored id silently
  changes which model runs.
- Owner: `crates/routing/src/catalog.rs`,
  `crates/fabric-runtime/src/graph/canonical.rs`,
  `crates/fabric-runtime/src/graph/patch.rs`,
  `crates/cli/src/fabric/graph_relay.rs`, `src/fabric/interface.rs`,
  `crates/fabric-runtime/src/graph/next_step.rs`

### Bundled template declarations

The shared `TemplateLibrary` parses and structurally checks every bundled
template, and the shared `Compiler` applies its declared parameter schema before
admission. The CLI catalogue exposes those declarations.
- Why: adding a bundled template must not need another per-template CLI
  subprocess to prove its schema is accepted.
- Owner: `crates/fabric-runtime/src/graph/template.rs`

`after_settled` orders a node after its predecessors settle in any state without
propagating their failure; they stay visible in the graph outcome. Inputs may
select outputs from either kind of direct dependency; unavailable optional
outputs stay absent and required outputs still gate admission. When loop
expansion binds a source or gate target that was inherited as an ordering-only
edge, the source's success requirement replaces that ordering edge; a retry of
failed hygiene retains its settled-only source edge. Dependencies inherited
from an enclosing composite are checked against the full expanded graph and
remain attached to each round under their original graph identities, rather than
being renamed into the loop namespace.

### Implementation planning

Implementation templates compile to a writer by default. `--plan` or the template
parameter `plan=true` adds a read-only planner whose result the writer consumes;
`domains.fabric.implement.plan` sets the default, `--explain` reports its source
and an explicit parameter wins. `deliver` and `batch` accept `plan`, and a batch
item may override it.

`batch` expands over `items` into slices, each with its own managed worktree. A
slice's `after` names prerequisite item IDs; unknown IDs and cycles are refused at
compile time naming the IDs. `max_parallel` (default
`domains.fabric.batch.max_parallel`, overridable with `--set max_parallel=N`)
caps concurrency, and queued slices show `waiting` with reason `cap` or `after`. A
dependent slice starts from the current integration head after its
prerequisites integrate, an independent one from the graph's pinned base, and
each integrates into `integration_branch` as it settles. A slice whose worktree
the host has only planned is not yet on any branch, so pre-attempt admission
skips its delivery-target comparison and provisioning verifies the checkout it
creates. A merge conflict pauses only that slice (`blocked`, with conflicting
files) and the rest keep running. `run --explain` runs the same admission checks,
so its preview cannot pass where the launch's admission refuses.
- Why: single writers start without an implicit planning stage, and batches need
  per-slice routing, ordering and bounded concurrency with isolated conflicts.
- Owner: `src/fabric/interface.rs`, `src/graph_interface.rs`,
  `crates/fabric-runtime/src/graph/template.rs`,
  `crates/fabric-runtime/src/graph/transitions.rs`, `crates/run/src/delivery.rs`

### Graph admission and refusal causes

Launch, retry, edit and relay add/edit build the complete candidate in memory.
Requester binding and PATH, extension syntax (`GraphInput::validate_input`),
prospective loop expansion, structural host limits, the checkpoint envelope and
effective input policy must all pass before anything is published, and the
journal lock covers reading the original state through publication. A refused
candidate leaves the checkpoint and execution binding unchanged. The pure
`admit_candidate` gate owns admission; entry points keep no separate resume
validators.

A graph's subject (base, head, origin, policy) is resolved once at admission and
stored on the execution; read-only nodes bind to its head; status shows it under
`checkpoint.subject`. Nothing inside an admitted graph re-resolves a ref, so a
later push or commit on the source cannot change what its lanes read. The
subject records `repository`, `base_ref` and `policy_source` as credential-free
provenance, `followed_from` for any `follow_latest` re-pins, and the reserved
`Continuation` origin for a predecessor graph name (#3972; no producer yet).
`head_check` is a status slot for a later result-read comparison, not a stored
fact in this batch.

A structural limit at first admission refuses without publishing. A running graph
that later exceeds one (during expansion or after a host limit is lowered) saves
a `StructuralLimit` pause and resumes once the limit is raised; a cancelled or
settled graph with no pending recovery saves none. A verdict correction that
cannot fit keeps the pause on its failed lens until retried. Only a typed
structural overrun gets `StructuralLimit`; malformed fragments stay
`InvalidPlanExpansion`. Persisted topology is checked before prospective
topology, so a corrupt checkpoint keeps its node and `bad_checkpoint` diagnosis.
Extensions have no separate cap; the retained extension list counts toward the
checkpoint envelope. A validator rejection — plan, composite, schema or output
kind — carries its node and reason through the candidate into `dispatch_refused`,
so the repair text that says to fix the named node and reason can be followed.
The typed fact still owns the next action; only the detail takes the reason.

Refusals may name node IDs, loop keys, field paths that passed the identifier
grammar, host-owned rule identifiers and schema positions, and a display-sanitised
host-owned path carried with a named confinement rule, and never echo free-form
caller text such as prompt or brief bodies. `SchemaPath` keeps schema
positions only. Graph status keeps route fields verbatim. Over-length values or
control characters warn without dropping the values. Limit causes name the host
limit, never the supplied value; CLI stderr, diagnostic JSON and relay details
project the same cause, and warnings return in command and relay receipts,
detached launches included. Under `secrets`, an operator retry brief holding an
exact known credential value warns and proceeds (never opening credential
stores); under `off` the check is skipped. Automatic writer restarts reuse
accepted input.
- Why: a refusal must neither publish rejected input nor copy it into diagnostics.
- Owner: `crates/fabric-runtime/src/graph/candidate.rs`,
  `crates/fabric-runtime/src/graph/refusal.rs`, `src/fabric/interface.rs`,
  `src/fabric/graph_execution.rs`, `crates/cli/src/fabric/graph_relay.rs`

### Composite settlement

A composite's state, outputs and error summary derive from its members while its
own `when` condition holds; a composite skipped by its own condition keeps that
state whatever its members. An explicit `GraphPatch` skip of a composite stays
authoritative until a later replacement or retry supersedes it, and a patch that
replaces or skips a member recomputes the affected active composite boundaries in
the same checkpoint. A node whose resolved `when` is false remains visible as
skipped and needs no launch route; active agent nodes still require one.
- Why: recovery must validate a checkpoint against the topology it records.
- Owner: `crates/fabric-runtime/src/graph/composites.rs`,
  `crates/fabric-runtime/src/graph/patch.rs`

Review panels settle with partial coverage by default. The panel keeps successful
evidence, marks its verdict inconclusive unless blocking findings require
changes, and names unavailable lenses in its result and coverage warning. A
shortfall warns; a project floor declaring `hard = true` refuses when required
lenses or the reviewer minimum are missing.
- Why: an unavailable reviewer must not discard useful evidence, while a project
  may require coverage for its own boundaries.
- Owner: `crates/routing/src/review.rs`, `crates/cli/src/fabric/graph_relay.rs`,
  `crates/fabric-runtime/src/graph/template.rs`

### Session-ready steering

`provenant steer` accepts bounded, operation-idempotent instructions for the exact
running graph attempt. Each has its own durable text and receipt, and settlement
combines them in arrival order into one continuation. The route digest binding a
steer covers session identity (provider, model, effort, account, host-native
lane), not route-selection history, so a same-identity continuation always
resumes.

Delivery is a queued turn at the next boundary by default: no live injection
and no interrupt. `domains.fabric.steer.delivery = "queued" | "now"` sets the
host default (`queued`), and `provenant steer --now` overrides it for one call.
`provenant steer --explain` reports the effective delivery mode and the layer
that set it without steering. The owner refuses a route that advertises
unsupported continuation when `domains.fabric.steer.fallback = "refuse"`, with
a typed unsupported receipt before saving the steer. Otherwise its text is
durable at once and the live attempt keeps running. The host's shared
adapter stream decoder records the first validated session identity against the
admitted route and spawned process; after settlement the graph resumes the
same provider, model, account and session with the saved text as the next user
turn, keeping writer custody. When the
session is unavailable the default `fresh_with_handoff` starts a fresh session
with the accepted brief, previous bounded handoff and queued steer text;
`refuse` keeps the steer without a successor. A route, account, session or
process identity mismatch is fatal and never takes the fresh fallback. Adapters
advertise `continuation` only when their run path can retain and resume the
session; other routes are `unsupported` and use the configured fallback.
Concurrent continuations are spaced by `domains.fabric.steer.restart_spacing_ms`.

Session readiness is evidence for how the next turn is delivered, not a gate on
accepting the text: a running attempt is never refused for lacking a session.
A settled target can hold a note only while another attempt for that same target
will run to read it (`lanes.steer_settled=queue`). A live sibling does not read a
node's note, and a completed or cancelled graph, or a terminal attempt with no
continuation for its node, refuses with `steer_graph_complete` in both human
and JSON output. The repair names the command that starts a new round on the
same worktree (`provenant run implement --worktree ... --brief-file FILE`). A
finished task is terminal for this rule: success never admits a follow-up
attempt, even when the steering was queued while the writer was live; the note
stays accepted and resolves as not-continued. Status and wait say so in human output
through the typed `STEER_NOT_CONTINUED` warning on the attempt, which names the cause in
plain words and the remedy (start a new run with the note) and never shows the note.

`--now` keeps the session-preserving restart. Once the text is durable, it
requests a `Steered` stop through custody only when the running attempt holds a
validated, live session bound to its exact route; settlement then resumes that
same session with the saved text. The typed `STEER_INTERRUPTS_ATTEMPT` warning
announces the interrupt and names the delivery and fallback sources before it
happens. Without a retained session the attempt is left running and the call is
refused with `steer_session_unavailable`, because an interrupt could not resume
the same session. No other path writes a `Steered` stop for a steer: the queued
default never interrupts, with or without a session.

A writer's continuation reuses the retained worktree, including edits left
uncommitted when a turn finishes naturally. Admission waits for
settlement to release the steered attempt's custody: steering stays queued and
the reaction is retried, never dropped. A custody or writer-lineage check that
fails while admitting a steer continuation is a typed continuation refusal, not
an "invalid run record": the accepted text and the settled attempt stay intact.
When that writer committed after the predecessor was sealed, admission re-pins
to the descendant under the same lane custody and warns with both ids; a head
that moved elsewhere stays a refusal that leaves the graph needing retry. Whether
refused during admission or before provider launch, the recorded continuation
refusal pauses the graph with a retry remedy, even when all nodes are settled.
The checkpoint reloads with the settled attempt intact so that retry can proceed;
the refusal does not replace the predecessor with a refused successor or report a
failed graph outcome. The accepted text and
any admitted successor remain available in the run record.
An explicit stop of an attempt holding accepted steering resolves it as not
continued (`terminal_stop`). When placement or
the run owner is temporarily unavailable, the graph journal persists a bounded
steer intent for the work key and warns; tick replays the original operation from the control ledger
under its original requester, a committed control receipt precedes queue
removal, and identity or lineage conflicts never take this path.

For native launches the host records one session root for the final prepared
candidate, bound to the selected provider, model and account. Settlement and the
next launch check that selector against the sealed applied route; no mutable
account-registry lookup or home scan can redirect identity. The provider receives
the exact saved session ID, its stream decoder must confirm identity and route,
and missing, expired, unreadable or contradictory state stays not-continued.
Native account state is never scanned or copied into the successor, and
settlement scratch cleanup preserves the predecessor's session state until the
continuation has launched. A refused continuation keeps closed facts (authority
rule, field, failure kind) into its settled reason; provider output and identity
values never supply that explanation.

For an independently requested `steered` stop, the guardian preserves its typed
reason through exit publication. A live
identity conflict (and incomplete identity evidence from oversized, undecodable or
unreadable output) is sealed separately from the bounded stdout tail, and the
guardian routes a conflict through its protocol-rejection stop. A conflict is
fatal at every setting; for incomplete evidence settlement warns with the policy
source by default, and `policy.PROVIDER_IDENTITY_EVIDENCE_INCOMPLETE` can silence
the warning or refuse settlement and continuation. An undecodable frame reports a
line-numbered `MalformedFrame` defect and leaves the result unsettled. An
incomplete final JSON fragment is tolerated only after a delivered
`ExplicitCancellation` or `Steered` stop, and a parseable final record still
passes the shared adapter checks.

The receipt says `queued` only once the text is durable and claims no interrupt
or continuation. Status exposes `queued`, `resumed` or `not_continued`, the
operation and message IDs and the successor when known; the text itself stays in
the private ledger and is never echoed. `resumed` needs the child's observed
session to match the predecessor's and its sealed route to keep provider, model
and account; a fresh fallback records `fresh_session` on a conflict-free child
session and never claims to have resumed. Missing optional model telemetry does
not negate the acknowledgement, but a known contradiction fences continuation.
Busy, skipped, empty and uncertain launch results stay `queued`; a terminal
refusal, verified session mismatch or incomplete terminal proof under strict
policy becomes `not_continued` with a closed safe cause, durable in run. Replaying
an operation with the same text returns the same intent; reusing its ID with
different text conflicts. The host verifies launch evidence and ownership before
reading steering input and stamps graph, node and attempt identity from the work
key. If natural completion races readiness, settlement adopts the durable intent
when terminal session evidence is valid; a different typed stop wins.

Owner cancellation and continuation admission serialise on the parent attempt's
publication fence. A cancellation accepted before a child exists leaves a durable
explicit-stop intent; once the child exists, graph cancellation follows the
validated continuation chain to its current leaf. The intent never asserts signal
delivery. Steer and owner stops use supervisor's scoped `stop-intent.json`, and
`cancel.json` accepts explicit cancellation only. Settlement may preserve
committed work under an exact delivered steer or a current explicit cancellation;
a later cancellation vetoes continuation without rewriting the earlier stop
evidence, and a replacement intent, foreign requester or malformed record vetoes
the in-flight preservation token. Only the current live continuation leaf may
receive control, authenticated peer requests must match origin and receiver
identities, and missing, conflicting, terminal or unverifiable ownership is
refused.
- Why: stop meaning must not vary between admission, import, publication and
  continuation, and a lane must not direct another attempt.
- Owner: `crates/run/src/holder.rs`, `crates/run/src/settlement.rs`,
  `src/fabric/steer.rs`

### Graph cancellation intent

`stop` first writes a bounded request under a short control lock separate from
the graph journal lock, bound to the graph plan and instance and naming the graph
or one node subtree. A launch owner checks requests at graph and attempt binding
boundaries and saves the cancellation fence before acknowledging and removing the
request. A stop that finds the journal busy returns `cancellation_requested` with
its request ID and pending acknowledgement, after asking every attempt named by
the last saved checkpoint to stop through its stop marker, which the launch
forwards into its in-flight cancel token; re-reading status enqueues nothing.
The owner keeps the accepted attempt receipt before applying cancellation, and a
resume cannot clear a newly acknowledged stop in the same advance. An advance
that is already launching a node forwards a recorded request into that launch's
cancel token, so a node still preparing (with no attempt record to stop) unwinds
instead of waiting out its Git or provider timeout.
- Why: a launch may hold the journal lock while preparing a writer, but stop must
  stay durable and available during that work.

### Sources and read roots

Read roots grant reading only, limited to the project, its linked worktrees and
configured roots. A pinned `source` fixes a node's subject before its first
attempt and is materialised as an attempt-owned tree, so later edits cannot change
what a reviewer sees; a missing subject fails closed. A `head` source pins the
newest commit of a writer's continuation chain, and the runtime never resets or
creates a worktree to satisfy a binding. Credential-store and project-local agent
configuration overlaps follow
[plans refuse unsafe roots](supervisor.md#plans-refuse-unsafe-roots).
- Why: scouts share read access while review and repair keep one immutable
  subject.

### Read source and writer base

`lanes.read_source` selects the read-only tree and is resolved once at admission.
`auto` (the default) pins the fetched upstream when the checkout is behind it and
otherwise pins checkout HEAD; `live` reads the live tree locally and is pinned to
HEAD on a peer with `READ_SOURCE_PINNED_FOR_PEER`; `default_branch` pins the
fetched default branch; any other value is a Git ref. `--source` accepts the same
vocabulary and overrides configuration. The admitted subject's `policy_source`
is a typed provenance source (`{layer, origin}`) naming the layer and the exact
file, key or flag that chose the pin. A repository file that still says `checkout`
warns `READ_SOURCE_VALUE_RENAMED` and resolves as `auto`; it never acts as `live`.

A writer's base is selected separately by `lanes.writer_base`: `default_branch`
resolves the remote the read-source resolver finds (never a hard-coded
`origin`), `checkout` pins the caller HEAD at admission and any Git ref pins that
ref. Explicit `--base` always wins. The admitted commit is the one provisioning
creates the writer branch from (a peer placement resolves its own). The run
result reports `writer_base` with its commit and source, and a fallback warning
names the key that chose it. Graph
subject policy itself is always pinned; `follow_latest` applies only to a wait
and to the local `live` read choice.

A relay admission stores one schema-versioned typed receipt with its request
digest in the patch record; replay returns it with `replayed=true` whatever the
current worktree-layout configuration, and a missing or malformed receipt is
invalid.

### Writer continuation

A writer that `continues` an upstream `pr` or `push` writer reuses its worktree
and branch, so repairs update the same pull request. An authored writer id binds
to its unique expanded root writer, including inside repair loops whose local
continuation has the same name; continuing writers do not become new roots.
The host pushes without
force and refuses a mismatched branch.
- Why: a repair must land on the reviewed PR and never rewrite a moved branch.

### Deterministic gates

Gates decide without a model or attempt and save the decision before dependants
run. CI gates query the exact pinned SHA, and unavailable checks or policy fail
explicitly. The `domains.wait.pr_*` settings (conditional requests, intervals)
change forge-observer request cadence only, never a gate verdict. A wait's own
subject policy is separate: `domains.wait.pr_head_policy` (`pinned` by default,
or `follow_latest`), `domains.wait.pr_head_source` and
`domains.wait.pr_head_unpinned` decide how a PR head is pinned and what happens
when it moves; none of them changes a gate verdict.
- Why: deterministic decisions need durable evidence without a launch.

The [delivery queue target](delivery-queue.md) extends these graph capabilities
with bounded conditional cycles, escalation and durable item scheduling.

### Bounded loops

Admission counts every possible round. A body writer integrates by fast-forward
only and never merges. Exhaustion pauses the graph without delivery, and an
extension never adds rounds twice. Admission treats the edge into a later round
as a retry on the previous outcome, rather than carrying that round's success
requirements into its failure path.
- Why: repeated review and repair needs bounded admission and a human decision at
  the bound.

### Fix-round invariants and split-verdict adjudication

A blocking finding names the invariant it breaks in its top-level `class`. A
finding without one is warned first at settlement; a blocking finding without
one is refused. A fix round returns invariants, not patched sites: for each
invariant its `repair_item` carries the sweep query it ran, every site it changed
and the test that pins the invariant. Later rounds use the sealed
`domains.review.later_rounds` policy. In delta mode they review
`last_reviewed_head..head` with the ledger's unresolved findings and invariants;
only lenses with open findings run again. A moved base, an unattributable delta,
or an invariant whose only lens was unavailable widens the scope to full. A lens
may raise a new invariant, which then follows the same contract. Two distinct
findings with the same invariant are one shared flaw and route to the principal design continuation.
Distinct member verdicts on one head, including approval and inconclusive, are a
split and go to one adjudication node keyed by the stable review-chain owner and
pinned head; the read-only adjudicator uses the resolved
`domains.review.adjudicator_route` and the panel members' pinned head when one is
recorded. Panels in the same chain and head reuse that adjudicator; a different
chain or head gets its own. The adjudicator receives the chain's conflicting
verdicts and findings. Once admitted, it must succeed with a verdict before its
panel can pass; the original panel verdict cannot substitute for a failed or
missing result.
If another split panel for the same chain and head settles after that
adjudicator succeeds, continue the same adjudicator node with the union of its
known panels. Preserve the prior attempt history and an immutable receipt for
its pinned head, prior verdict, output digest, the panels consumed by that
verdict, the newly added panel IDs and the complete prior output snapshot as
separate fields; the journalled expansion history retains each attempt's full
input union. Keep the snapshot even when the provider supplies no immutable
attempt reference, and enforce the existing 32 MiB prompt-store blob cap. Clear
its current output and verdict before the new attempt. Downstream gates wait for
that fresh adjudication; they cannot consume the superseded verdict. The
continuation is a journalled revision so replay resumes the same node and input
union.

Before admission, every split panel must have succeeded with a usable verdict,
complete findings and no partial output. The adjudicator must return every full
input finding under its qualified identity with an explicit disposition. PASS
is invalid while a blocking finding remains, including boundary and data-loss
findings until evidence falsifies them.
A split in a nested lens group remains visible when a panel synthesises its output;
the adjudicator receives the outer panel's synthesised findings.
A panel whose members have different pinned heads cannot be adjudicated as one
split. It returns `VERDICT: PASS` only when
no blocking finding survives; otherwise it returns `VERDICT: FAIL` or
`VERDICT: INCONCLUSIVE`. An upheld finding therefore reaches the gate as a
successful `FAIL` verdict and can route to repair. The split itself never starts
another round, though an upheld changes-request legitimately needs repair.
- Why: writers patch named sites and repeat a flaw elsewhere unless the invariant
  is named and swept; lens verdicts drift when a panel re-runs without a shared
  rubric, and no node resolved a split verdict.

### Nodes that need the owner

A graph never files a request. A node that needs the owner pauses or settles
blocked with a typed cause (an exhausted loop, a blocked lane, a delivery park,
a waiting land, the `review-repair` scope gate), and replay never creates a
second pause. The owner resolves it with `retry` (`--extend`, `--brief`) or
`stop`; `status` and `wait` show the cause. The `review-repair` scope gate is
evaluated by the host: it passes when the design is within scope and not a
one-way door, and otherwise settles blocked with `owner_decision`. Nothing
approves a gate in place, and silence never grants authority.
- Why: the owner reads one typed state, and a graph cannot hold a question that
  chat, the session summary and the tracker already carry.

### Land nodes

Graph landing uses the [landing authority policy](cli.md#landing-adds-no-merge-authority).
Under land policy `chair` the node waits, blocked, for the chair to land the
pull request at the recorded head, and only observes the merge. No graph action
approves a land.
- Why: a graph cannot confer landing authority.

### Typed node outputs

Settled outputs are bounded and passed to dependants as untrusted data. Invalid
verdict evidence fails a consuming gate and full findings stay retrievable.
Oversized findings use content-addressed graph text while the checkpoint keeps a
bounded summary and reference.
- Why: dependants need evidence without copying or trusting transcripts.

### Publication boundary

Local execution, graph inputs and retained state stay raw and lossless under their
custody and integrity controls. The [disclosure policy](supervisor.md#disclosure-and-safe-git-evidence)
governs egress only: graph and peer exports, forge content and fixture exports.

`PeerAction::Output` declares an `OutputAudience`. A graph execution claim is not
authorisation: the receiver binds the authenticated actor, retained launch
receipt, origin work key and requested attempt before allowing graph transport,
and the sender derives the claim from the retained upstream attempt. All
cross-host payloads, authenticated execution submissions and results included,
pass through `CrossHostTransport`, and authentication never exempts disclosure
policy; same-host execution stays raw. With masking enabled, hand-off attachments
are decoded and projected as text or withheld when they cannot be inspected, and
peer output projects the complete verified text before paging with published
lengths and digests. Projection selects declared free-text fields and keeps
envelope keys, tags, identifiers and metadata; a projected stop handoff keeps its
sealed cause, and already projected pages pass through encoding untouched.
Binary output, over-bound projections and event pages that cannot be fully
projected are withheld.

### Checkpoint before launch

Transitions are pure reducers; the scheduler saves the checkpoint under a stable
attempt key before it launches, so replay returns the existing attempt. A
checkpoint missing launch evidence or its actor is refused.
- Why: a restart must never launch a node twice.

### Checkpoint envelope

Admission bounds the worst-case checkpoint before saving the plan. The fixed
checkpoint envelope is 32 MiB, including the full handoff projections,
pending-steer reserve and worst-case configured `on_stop` defaults for graphs at
the default node limit. Graph text,
identity fields and object keys keep their exact bytes in local state and
execution context, through captured fragments, retries, template substitutions
and expansions; heuristic content inspection warns with the field and rule
without revealing the match or refusing. Schema, cycle, conflict and
journal-integrity checks stay mandatory. Content-addressed storage externalises
bytes without rewriting them, every strict read and digest check verifies the
stored bytes as stored, and normalising is idempotent and never repeated after
admission. Resume never fills templates or rewrites a sealed submission, and a
resume path or document hash selects the retained graph identity and its sealed
execution as an exact graph ID does.

Save validates the inline checkpoint before externalising text, then verifies
that durable blobs reconstruct the same representation before publication. The
strict decoder verifies both the envelope digest and the base plan digest, so
publication and landing review reject the same corrupt state. A save writes a
durable observation marker before publishing its checkpoint. The host tick takes
the graph lock, follows the committed checkpoint event chain, appends each missed
checkpoint observation and advances a per-graph cursor before clearing the marker.
Uncommitted event tails are skipped; the first linked revision may root at an older
unlinked checkpoint event, while later missing predecessors are errors. A link digest
protects predecessor metadata, and identical retry rows represent one publication.
Failed ingestion leaves the marker for retry. Byte-identical corrupt checkpoints are
reported once while their marker remains, and one corrupt graph does not hold up other
dirty graphs. Saves therefore do no
shared-stream indexing work, while the append-only graph journal remains the source
for every committed checkpoint observation. A save whose schema version, digest
and envelope extensions equal the stored checkpoint's publishes nothing: no event,
rewritten checkpoint or reservation, or observation, because a waiter watching
those files would wake itself. It still makes the pending marker agree with the
stored state and syncs the directory, so an interrupted publication converges and
a repeated save claims no durability it lacks. A scheduling pass that only
observes an accepted attempt opens no launch window, so it changes nothing to save.
`graph::checkpoint_digest` and
`graph::graph_plan_digest` own the identities; hand-built fixtures use
`FileJournal::prepare_fixture_checkpoint`, and production saves never repair a
supplied plan digest. An active expansion pause and the graph pause must agree:
a structural or stop pause yields any active expansion pause, a settled fallback
refreshes the pause it consumed, and a disagreeing pair is quarantined once by
the tick rather than saved again. Corrupt-checkpoint reporting and quarantine
are in [state](state.md#graph-checkpoints-cover-persisted-text). Landing skips unusable
review sources, keeps their graph identities in report warnings, and refuses only
when no independent approval remains.
- Why: an accepted graph must be able to save its checkpoint, and no reader may
  see a state another reader rejects.

### Route fallback

A node moves to its next route on a typed pre-launch authentication, quota or
adapter refusal with custody released, or a classified refusal of a launched
read-only attempt within its [retry](retry-owner.md) budget. The explicit
`provider_stalled_retry` outcome is the opt-in exception: run-side custody stops
the stalled provider before the graph advances, and the switch consumes that
same retry budget. Its next route reuses the node's worktree so any partial
effects remain visible to the retry. Fail-policy stalls and uncertain launches
never switch. A sealed stop cause controls the next step for a pre-launch
refusal too; the outcome supplies a fallback cause only when no stop was sealed.
A failed fallback settlement uses the sealed stop cause's advance code whenever
one is present; without one, it uses the applicable fallback or refusal code.
The note retains actionable refusal or fallback denial detail. The run receipt and
refusal detail identify a pre-launch refusal from the latest attempt outcome,
independently of its advance code.
When a same-route continuation cause has no next route or explicit `on_stop`
override, the graph starts a fresh attempt on that route; `fallback_route_pinned`
is reserved for depleted causes without a sealed stop. An `on_stop` override
that suppresses that continuation still fails under the sealed cause's advance
code, not the provider outcome's label or a fallback denial code, even when
another route remains: a lost lane token is never reported as `auth_required`.
- Why: preserving a writer's partial work makes an explicit stall retry safe to
  inspect and continue, while the retry budget bounds route changes.

### Graph delivery

Graph delivery opens at most one final PR, only after every active path succeeds
and custody is released; settlement advances only the matching graph.
- Why: a partial graph must never publish, and settlement must not scan unrelated
  graphs.

## Peer hosts

Each host owns its records and liveness; an unreachable peer is unknown, not
dead. A reachable peer relays its own census-observed writer presence with the
attempt record, so the launching host reports the same running, unattended or
settling row the owner sees; the age of relayed output events never proves
liveness. When such a row needs recovery, its `next:` hint names the peer's own
graph target and the host that owns it, where `reconcile` can resolve it. An
uncertain remote mutation is resolved by the owner's receipt, never resent. Remote attempts bind the origin identity, transferred Git objects are
verified before use, and a protocol mismatch is refused before decoding;
reachable peer status relays the owner's authenticated presence and recovery
hints name the owning host. Cross-host text follows the configured disclosure policy. A peer locator
identifies a registered Git common directory, Git's verified worktree inventory
selects the checkout that owns project configuration, and a bare common directory
stays its own host-only layout root.
- Why: a remote guess or resent mutation could free a live lane or apply twice.

### Hermetic smoke

Peer feature actions declare their own wire protocol so an old peer is detected
before its action is decoded. `SMOKE_FIXTURE_PROTOCOL = 16` adds `smoke_fixture`:
`Create { nonce, recipe, root }` builds the deterministic fixture under the
configured home-relative `root` and returns its base and head commits;
`Remove { nonce }` forgets the binding and deletes it. The peer echoes its own
`recipe`, and a mismatch fails rather than passing two different fixtures off as
one. A peer below protocol 16 cannot run hermetic smoke and its result is
`unverified`, never a pass. The base `PROTOCOL` stays 14.
