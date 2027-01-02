# Test standard

`deliver` says how to triage a failing test and what to prune. The tests lens
reads this file too.

- Take expected values from the spec. Copying implementation output shares its
  mistakes.
- Use real entry points and real collaborators where practical, and mock only
  external edges. Call-count tests of owned collaborators pin the implementation.
- Assert a typed refusal code, not the sentence, which fails on harmless edits.
- A test that builds a state the types exclude, through an unsafe escape, says
  nothing about ordinary callers.
- Use snapshots when representation matters, and property or state-machine tests
  when they cover variations better than examples.

## Shared declarations

- Avoid hand-kept mirrors of declarations; keep independent expected values when
  they provide an oracle.
- Parallel worktrees conflict on shared hand-edited lists and recorded files
  every change must touch; discover by convention instead.
- Pin clocks from the same epoch the fixtures and seed use, never a hand-picked
  date that can fall before seeded data.

## Safeguards

- Prove once that an assertion helper fails on a known-bad input.
- Inject clocks, busy timeouts and limits, or wait for a state transition with a
  bounded poll; never wait out a real timeout.
- Compare unordered collections as sets and seed every RNG.
- Make every skip visible with a reason and an owner or issue.
- Put timing and performance claims in an opt-in benchmark, not the default run.
- For risky logic, mutation testing on the diff (`cargo mutants --in-diff` or the
  language equivalent) finds weak tests. Review panels run it only at crucial or
  terminal risk.
