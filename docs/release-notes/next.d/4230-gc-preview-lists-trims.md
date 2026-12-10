## Fixes
### Lanes and settlement
- `provenant gc --dry-run` now lists every attempt scratch that `gc --apply` would free or trim. On a large store the preview's shared size measurement ran out and dropped most finished writers from the list: one host previewed 3 writers where a real pass would also have trimmed about 133. A size the preview could not measure now shows as unknown (`null` in JSON), not 0 bytes, and the reclaimable total says unknown instead of undercounting (#4230).
