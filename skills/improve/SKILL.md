---
name: improve
description: "Use to learn from runs and incidents, evaluate agents or prompts, or audit and write skills."
---

# Improve

Change process on evidence, choosing the best-supported remedy for the
observed cause. A clean routine cycle returns `no change`.

## Retrospect

Read available telemetry, review and repair history, escaped defects, PR threads,
human corrections and test-suite health. Mark absent evidence `unknown`, never
success inferred from a clean final answer. Use `provenant help telemetry` to
choose the cost, value and trace views. A suite that only grows is a finding.

Cluster failures by cause (spec, test, skill, instructions, routing, tool,
context, authority) and propose per cluster the best-evidenced change with its rationale,
owner, destination and success measure. Turn a representative failure into a
deterministic test or fixture before claiming improvement. `improved` needs a
passing regression gate and comparable later runs; underpowered or confounded
evidence is `inconclusive`. For comparisons across releases, experiments or
instructions in local Claude, Codex and lane histories, use the
[history audit](references/history-audit.md).

## Evaluate

Prefer an execution oracle (hidden tests, type checks) and grade with a model only
what execution cannot establish, blind to the arm. Freeze the tasks, criteria,
arms, seeds and repetitions before looking at results, and keep held-out samples
apart from those used to tune. For a skill, compare the candidate with no skill
and with the previous version. Record the actual model,
harness, effort, cost and failures per arm, with raw numerators and denominators.

## Skills

A skill earns its place with the few rules a capable agent would otherwise get
wrong; everything else is cost paid on every load. Audit read-only with
[skill audit](references/skill-audit.md); write or revise under a grant with
[skill author](references/skill-author.md).
