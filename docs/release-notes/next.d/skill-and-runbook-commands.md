## Fixes
### Chair and console

- Correct commands in the skills and runbooks that the CLI rejects: `lanes.writer_dirty` is set with `provenant config set`, a lane's pull request policy with `--set attempt.pr=VALUE`, and `provenant ci failures pr N` reads a pull request. The `tracker` skill names the `issueType` JSON field and no longer suggests a label a repository may not have.
