## Fixes
### Telemetry and providers
- `telemetry ingest --incremental`, which hooks start in the background, no longer rereads every transcript on each run. Past about nine thousand transcripts its cursor file was discarded as too large, so every run started again from the beginning (29 GB and over two minutes of CPU on one host). Cursors now load up to their byte cap and are dropped with their transcript, and hooks start no worker within five minutes of the last finished run (#4212).
