---
name: scope
description: "Use to turn a rough or unsettled request into a spec, interview, spike or prototype."
---

# Scope

Scope settles intent and authority so a fresh agent can build and verify the
work without asking. Weigh the `deliver` skill's engineering stance as concerns,
not specs, and record the call.

## Digest

Give the owner a one-screen digest in chat and record it in the session summary
and the tracker issue as assumptions, then proceed:

- outcome, and the number of criteria
- risk tier and authority (paths, effects, expiry)
- one-way doors: release, publish, send, spend, destroy, widening authority
- assumptions, and open calls with a recommended default for each
- the structural option beside the small one, and a recommendation

Park a branch that needs the owner, list the call in the session summary
`needs_you` and carry on with the rest.

A spec is the best current statement of the outcome and can be wrong. An
implementer may not silently weaken it; it raises a flaw with evidence in the
declaration `decisions`. The chair may amend or drop an agent-written criterion on
that evidence by editing the spec in place and recording the evidence in an
issue comment. Owner-written criteria, one-way doors, widened authority and
tightened acceptance still need the owner; when authorship is unclear, treat a
criterion as the owner's.

## Size to the class

A bug is repro, expected, observed and an invariant or minimal regression check.
A task has 2 to 5 criteria, a feature about 10. Anything larger is an epic: a
`Done when` plus backlog lines.

State what and why, plus one-way-door constraints, and leave design to the
implementer unless a decision has a rejected alternative. Write each criterion
as one observable statement, `When <event>, <behaviour>`, tagged `[test]`,
`[command]`, `[capture]` or `[review]`. Say how verification catches a wrong
implementation. Give each deletion or move one owner. A verification step beyond
the stated outcome names the failure it prevents and how likely that is, or it is
left out, because every later implementer must honour it. Boundaries cite a
recorded real boundary or their reason.

## Modes

- **Interview or spike:** use [interview and spike](references/interview-and-spike.md)
  to settle an open decision or test a falsifiable question.
- **Kept prototype:** the repository file is the source, indexed through
  `engineering-docs`; a private artifact copy may present it.

Shape open work with the `plan`, `explore`, `research` and `design` templates;
the briefs in `references/` supply scouting, research, architecture,
acceptance and critique questions. Read-only scoping grants no build authority.

## Home

The spec lives where the repository's process says: by default the issue body
(`tracker`), which dies with the delivering pull request. Cite `path#Symbol`,
never scratch files.
