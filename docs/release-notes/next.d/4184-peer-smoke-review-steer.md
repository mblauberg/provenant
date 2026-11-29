## Fixes
### Fabric
- A review placed on a peer no longer refuses with "cannot find review merge base" when its subject is a commit a peer writer made there. The receiver derives the review range in its own checkout, which holds that commit (#4186).
- A peer submit left unresolved is no longer blocked as `launch_retry_exhausted [home_unavailable]` while the peer runs it. Waits that advance a graph with a submit sealed for a peer now get the remote advance budget, and once a submit is unresolved, a failure that never reached the peer keeps it unresolved until the peer answers or the admission deadline passes (#4184).
- A peer-placed node whose first attempt stopped on quota no longer runs again after the peer's graph redrew it and finished. The origin now settles on the peer root's final attempt (#4185).
