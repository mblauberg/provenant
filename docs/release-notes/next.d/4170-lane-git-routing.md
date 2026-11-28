## Fixes
### Lanes and settlement
- Lanes on adapters without a shell prefix keep their private Git view first on `PATH` after the user's zsh or bash startup files run, so their commits are harvested. A lane whose bound branch moved in the host repository while its private view stayed at base is now held for review with `LANE_GIT_BYPASSED_PRIVATE_VIEW` instead of settling as a clean success. (#4170)
