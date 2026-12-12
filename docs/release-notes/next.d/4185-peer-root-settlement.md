## Fixes
### Pipelines and graphs
- A peer-placed node settles on the receiver graph's latest terminal attempt once that graph drains, instead of restarting the work from the first attempt's quota stop. (#4185)
