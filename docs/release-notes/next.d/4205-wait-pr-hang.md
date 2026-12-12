## Fixes
### CLI and install
- `provenant wait --pr` now settles within one poll of the last check on its head concluding, including heads with no required checks configured and required checks that concluded skipped, and reads CI through the one shared observer transport the landing gate uses instead of the event journal. (#4205, #3510)
