## Fixes

### Pipelines and graphs

- Graphs saved before 2.14.0 read again. The 2.14.0 install skipped the graph checkpoint upgrade, so those graphs reported "unsupported schema version 4" and showed no rows. Older checkpoints now upgrade as they are read, and `provenant upgrade` reruns the store upgrade beside live lanes, leaving any graph a lane holds for its next save. (#'4247')
