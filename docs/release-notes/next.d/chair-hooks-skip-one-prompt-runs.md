## Fixes
### Chair and console

- Chair session hooks no longer send checkpoint and custody text to runs started as `codex exec`, `codex review`, `claude -p` or `agy -p`. The subcommand or flag must come first; any other command line, and OpenCode and Cursor, still receive it.
