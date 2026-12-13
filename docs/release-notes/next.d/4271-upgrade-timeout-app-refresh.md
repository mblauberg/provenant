## Fixes

### CLI and install

- `provenant upgrade` names the step that ran out of time, resolves the latest release through the github.com `releases/latest` redirect instead of the unauthenticated API, reports an API rate limit with its reset time, and refreshes the app as a resumable step after the CLI is installed so a CLI-only success is not reported as a host failure. (#4271)
