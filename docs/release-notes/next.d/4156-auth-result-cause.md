## Fixes
### Accounts, quota and routing
- A provider result that reports an error but names a login failure (for example `Not logged in · Please run /login` with a `success` subtype) now settles as the typed auth cause with the login remedy instead of a generic error that blocks settlement. (#4156)
- A `steer --now` successor that falls back to a fresh session now keeps the account its predecessor actually used, so its authentication environment is not replaced by a default-account redraw. (#4156)
