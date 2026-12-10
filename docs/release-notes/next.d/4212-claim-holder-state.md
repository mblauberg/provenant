## Behaviour changes
### Lanes and settlement
- `provenant fabric claim verify branch:NAME` now reports `holder_state`, the state of the attempt the claim names, whichever session launched it. A state such as `running` shows the branch is in use. `terminal`, `unknown` or no claim does not prove that it is free (#4212).
