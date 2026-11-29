## Fixes
### Fabric
- A graph launch that a peer accepted is now recorded from its receipt even when the first read of the new attempt fails, so the origin no longer counts it as a timed-out launch and replays it until `launch_retry_exhausted`. Each peer launch try also gets at least one full peer exchange (`limits.peer_seconds`) rather than whatever is left of a reader wake or tick slice (#4176).
