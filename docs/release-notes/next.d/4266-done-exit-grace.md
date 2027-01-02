## Behaviour changes
### Lanes and settlement

- A provider that goes quiet after its lane declares `done` is now stopped after 600 seconds, not 45. Codex prints nothing while it writes its final message, so this makes losing a finished review less likely; a longer silence can still lose one. A provider that hangs there holds its lane for up to ten minutes; if the lane's deadline comes first, the lane settles as a timeout rather than as done. OpenCode still ends after 5 seconds when it reports its turn finished and writes nothing more. `lanes.done_exit_grace_seconds` sets the wait (#4266).
