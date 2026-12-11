## Breaking changes

### Chair and console

- `provenant ask`, `inbox` and `answer` are removed, with the tool-event hooks that delivered answers and the Console Inbox window; `upgrade` removes the hook entries it registered. Open requests are dropped on upgrade, so before you upgrade run `provenant inbox --all-projects --state all --json > backup.json` with the old binary. Tell the owner in chat and list the item in the session summary `needs_you`, which is now free text. [Why](../../adr/0043-retire-the-human-inbox.md).
