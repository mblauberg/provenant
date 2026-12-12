## Fixes
### Pipelines and graphs
- Review convergence settings are sealed in graph checkpoints and drive later rereviews from the chain's finding ledger. `domains.review.later_rounds = "full"` keeps the full-head review scope; the default remains `delta`. (#4130)
