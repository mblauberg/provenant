## Behaviour changes
### Lanes and settlement
- A project that declares `build.prepare` no longer also gets the host-side `pnpm install --frozen-lockfile` before a writer starts; the port is its one dependency step, and the launch receipt records the skip as `build_prepare_declared`. A project with no `build.prepare` keeps the lockfile-detected install (`lanes.prepare_deps`) (#4220).
