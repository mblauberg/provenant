## Behaviour changes
### Lanes and settlement
- A writer worktree that `build.prepare` prepared no longer also gets the host-side `pnpm install --frozen-lockfile` before its provider starts; the port is its one dependency step, and the launch receipt records the skip as `build_prepare_ran`. A worktree the step did not reach (one added with plain Git, or one whose step failed) and a project with no `build.prepare` keep the lockfile-detected install (`lanes.prepare_deps`) (#4220).
