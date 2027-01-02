---
name: deliver
description: "Use to build and land approved work: briefs, root causes, tests, CI, review, repair, refactors and the outcome report."
---

# Deliver

Start from an approved spec: outcome, criteria with how each is verified, risk
tier and write authority. A missing piece goes back to `scope`; an engineering
call is recorded as `Decided (<source>): <reason>` and work proceeds.

The `deliver` template runs a writer through CI, review, repair and landing;
`implement` is one slice, `implement.fix` a known defect and `batch` several
slices into one integration branch. `orchestrate` holds the command shapes.
Apply the [engineering stance](references/engineering.md) to design, review and
tests.

## The brief

Give the writer the outcome, criteria, known owners and checks. When the cause is
unknown, run independent hypotheses in parallel through `explore` and reconcile
them into one reproducer before a repair starts.

## Writer rules

- Update the owned docs in the same pull request; a settled decision moves to
  its durable home (`engineering-docs`).
- Move every caller and delete the old shape without compatibility code.
  Persisted state follows the owning repository's format policy.
- When the spec is wrong, cite the evidence in the declaration `decisions` and take
  the best-evidenced option within write scope, recording why it beat the
  alternative. If no option serves the outcome, return the evidence to `scope`.
- Restructure against an oracle picked first: the compiler for type-driven moves,
  a reviewed codemod for uniform changes, a differential run or characterisation
  tests otherwise. Report the ownership and dependency delta.

## Tests

Never weaken an assertion to pass. Classify a failing test before changing it: a
defect (fix the code), a stale or rigid test (redesign or delete it) or rigid
code (redesign that). When a test and the design disagree, find out which is
wrong. Report each touched failing test as kept, redesigned, merged or deleted,
with a one-line reason.

Pin invariants at public boundaries and merge near-duplicates into table-driven
cases. Exact messages, counts, order and snapshots belong only where they are the
invariant. Delete duplicates, type-impossible cases, prose assertions and tests of
removed mechanisms. The [test standard](references/tests.md) has the safeguards.

## Repairing a red pull request

Give the repair writer the output of `provenant ci failures pr N` (several
numbers at once for several PRs) and `provenant pr status N`. Raw job-log reads
spend the forge quota and miss the failure summary. When the REST quota is
exhausted, read checks and releases through `gh api graphql`, which has a
separate quota.

## Judging review findings

When the chair runs review and repair by hand, judge each finding against the
code before a writer starts: a lens can be wrong and a writer patches what it
is given. Keep rejected findings, with the reason, out of the repair brief.
Group confirmed findings by cause and state the invariant under repair, so one
flaw is fixed once and its twin elsewhere is caught. The chair may overrule a
changes verdict with the reason on the pull request; a dispute at a real
boundary or over data loss needs a test or a second lens. After a shared flaw
or a third round, ask whether the design is wrong.

A blocking finding names the invariant it breaks: set the top-level `class` on
every finding to that invariant, so a repeated flaw is recognised by cause and
routes to principal design rather than another patch round. A fix round returns
invariants, not patched sites: for each invariant the writer sweeps for every
site, changes them all and reports `sweep`, `sites` and `pin` in its
`repair_items`, where `pin` names the test that holds the invariant. Round two
reviews that delta against the named invariants, not a fresh full panel. A
split verdict on one head goes to one adjudication node and returns one verdict;
the split does not start another round, though an upheld changes-request still
needs repair.

Spec: docs/specs/fabric.md#fix-round-invariants-and-split-verdict-adjudication

## Work without CI

- **Research:** `research` gathers sourced claims, each with a source, a date
  and whether it was observed or inferred; `synthesise` reconciles them.
- **Documents:** a read-only `verify` against the sources and criteria lists
  unsupported claims, not stylistic edits.
- **Agent output:** deterministic evidence (a diff, a recomputation, a test)
  before judgement. Stochastic behaviour goes to `improve`.

## Done

Exact-head CI and the review the tier requires meet acceptance. Write the
report for a reader who will not open the artefact. Lead with any decision
needed, then:

1. What changed or was produced, and where it lives.
2. Each criterion with its evidence, or `unverified` and why.
3. Review coverage: who reviewed, through which lenses, and what was not
   covered.
4. Assumptions made on the owner's behalf.
5. Follow-ups, each as a tracker issue or a named owner.

Before a publish, deploy or send, check that the authority covers this exact
revision and target; passing CI and accepted work do not grant it. Settle first
what proves success, where and for how long you will watch it, and the approved
way back, or that there is none. Afterwards prove the outcome at the target: a
command that succeeded is not the outcome. If it fails, contain the exposure and
take the approved way back or escalate; never improvise an irreversible recovery.
