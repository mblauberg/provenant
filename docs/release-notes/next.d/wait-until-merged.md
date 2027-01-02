## Additions

### CLI and install

- `provenant wait --pr NUMBER --until merged` waits for a pull request to merge
  (success) or close unmerged (failure), whatever its head or checks, and
  reports the merged head and merge commit. A refused or failed lookup ends it
  with the cause.
