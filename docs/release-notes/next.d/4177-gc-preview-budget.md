## Fixes

### CLI and install

- `provenant gc --dry-run` on a large store now previews every class it has time for. Before this fix, attempt scratch reaching `gc.preview_budget` ended the whole preview, and the stale-graph scan could run well past `--timeout`. A stopped preview no longer claims to have saved a cursor (#4177).
