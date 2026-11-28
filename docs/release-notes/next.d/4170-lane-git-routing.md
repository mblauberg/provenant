## Fixes
### Lanes and settlement
- Lanes on adapters without a shell prefix keep using their private Git view after the user's zsh or bash startup files run, in every startup mode, so their commits are harvested. A lane whose bound branch moved in the host repository while its private view stayed at base, or went unrecorded, is now held for review with `LANE_GIT_BYPASSED_PRIVATE_VIEW` or `LANE_PRIVATE_VIEW_UNVERIFIED` under every settlement policy. (#4170)
