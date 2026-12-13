# Install, upgrade, verify and remove
Owner: provenant-config
Anchor: [`managed.rs`](../../tools/front-door/crates/config/src/managed.rs); [`shared_settings.rs`](../../tools/front-door/crates/config/src/shared_settings.rs)

Invariants are in the [state spec](../specs/state.md); flags are in
`provenant help --all`. Install writes its receipt last, so rerunning `install`
recovers any partial or crashed install. For the shortest path from a fresh host
to a first lane, follow the [quickstart](../quickstart.md).

## Install

`./install.sh` installs the release for the checkout's exact tag, else the latest.
`--tag vX.Y.Z` selects one; `--source [DIR]` builds a checkout with its pinned
toolchain (`--yes` accepts a missing-toolchain install). Releases are
`aarch64-apple-darwin` only; other hosts use `--source`. The script verifies the
package SHA-256 before running anything from it. State defaults to
`~/.local/share/provenant/v2` and the binary to `~/.local/bin`; override with
`--state-dir`, `PROVENANT_STATE_DIR` and `--bin-dir` (absolute paths).

Agent installation finds `rustc` on the installing shell's PATH.
`provenant check install` warns if an installed agent PATH would stop a trusted
rustup toolchain being selected; reinstall from a shell whose PATH finds the
rustup shim.

A first install on a terminal prompts for providers, instruction files (replace,
append or skip), native harness hooks and Claude accounts. `--yes` and any rerun
with a receipt skip the prompts. A bare `provenant install --source "$RELEASE"`
targets every detected client CLI and `~/.claude-*` directory; with a receipt it
reuses the recorded targets and binary directory.

After installing, run `provenant init` in each repository you want Provenant to
work in. It detects the remote, default branch and toolchain, writes a minimal
`.provenant/ports.json` with only the choices a later read cannot re-derive, and
prints each choice with its source. It never overwrites an existing ports file:
it reports what it would add instead. The
[quickstart](../quickstart.md#3-initialise-a-repository) shows it in context.

Read the preview for the native configuration files it will write, and keep
clients and editors that rewrite those files closed from the preview through
`check install`: the installer checks for drift before each write, but that is not
an atomic compare-and-swap. In particular quit Claude Code when the plan writes
`~/.claude.json`. Managed instruction or skill links alone need no client closed.
Claude accounts live in exactly `~/.claude-$LABEL`; sign in there before
registering. `~/.claude` is a sign-in source, never an account.

```sh
PROVENANT="$RELEASE/bin/provenant"
STATE="$HOME/.local/share/provenant/v2"
"$PROVENANT" --state-dir "$STATE" install --source "$RELEASE" --harness claude --dry-run
"$PROVENANT" --state-dir "$STATE" install --source "$RELEASE" --harness claude
"$PROVENANT" --state-dir "$STATE" check install --source "$RELEASE"
LABEL=work
CLAUDE_CONFIG_DIR=~/.claude-$LABEL claude    # sign in, then exit
"$PROVENANT" --state-dir "$STATE" accounts register "$LABEL" --adapter claude --directory "$HOME/.claude-$LABEL"
"$PROVENANT" --state-dir "$STATE" quota tick
```

Repeat `--harness` per client (`claude`, `codex`, `cursor`, `agy`, `opencode`) and
`accounts register` per account (`--adapter codex` for Codex). Dispatch needs
registered accounts, and `quota tick` initialises quota state.

- A failed preview prevents writes.
- Hooks stay off on a first install. `--hooks on` registers each selected
  harness's declared native events ([hook behaviour](claude-hooks.md)). Omitting
  `--hooks` keeps owned hooks and refreshes unchanged ones; `--hooks off` removes
  unchanged ones and releases edited ones. An edited managed hook is preserved:
  follow the reported recovery before replacing it.
- Supported global instruction files link the release's instruction asset.
  Findings name the reason and source for any unavailable native integration.
  Provenant registers no MCP server; agents use the CLI.
- Occupied or foreign entries are refused. If the preview shows an exact match you
  accept, rerun with `--adopt-existing`.
- A directory that is not a registered account needs `install --harness claude`
  with `CLAUDE_CONFIG_DIR` set (`CODEX_HOME` for Codex); each directory is a
  separate target in the one receipt.
- `check install` compares binary, assets, receipt and owned entries for every
  target without repairing.

## Migrating from 1.x

Wind down every lane first. The installer validates the release and staged
install before publishing, then installs into the fresh v2 root. It copies
only `<state>/config.toml` and `host-id` from the default 1.x root and never writes that
root, so reinstalling 1.x rolls back; run state and the old receipt are not
migrated, and work started under 2.x stays in the v2 root (collect it with
`provenant output` before rolling back). Install replaces its declared current
artifact names. Select harnesses again by autodetection or `--harness`, then inspect
the 1.x root and client configuration yourself: leftovers outside the declared
names are yours to remove. A custom 1.x root is not copied; use a fresh custom root
and configure it by hand.

## Account sync

Every registered account directory holds the same managed skill links, managed
hooks and allow-listed shared Claude settings. `install`, `accounts register` and
`accounts sync` apply them; credentials, identity fields and user-owned entries
are never synced. An edited managed hook stays in place and is reported as
`relinquished_modified_entry`; an account with no managed hooks has relinquished
them until `--hooks on`.

Set the shared keys under `[domains.accounts.shared_settings]`. When
`check install` reports a settings conflict, `provenant accounts sync --adopt
ACCOUNT` makes that account the source and `--force-settings` replaces its values
from the source. For other account drift, follow the reported repair: preview with
`accounts sync --dry-run`, resolve unmanaged conflicts, then run
`provenant accounts sync`. After a partial write, rerun the command.

## Background agents

On macOS, the default-state install manages the peer and tick LaunchAgents; check
them with `provenant hosts doctor`. If a modified plist blocks install, move it
aside, boot out the agent with `launchctl` and rerun install. Peer setup is in
[Fabric hosts](fabric-hosts.md#macos-peers-and-the-login-keychain) and scheduled
collection in [GC](gc.md).

On Linux, the default-state install enables a user timer. To run it while logged
out, run `loginctl enable-linger $USER`.

## Upgrade

```sh
provenant upgrade
provenant upgrade --from-source /absolute/path/to/provenant
```

Upgrade needs a receipt. It preflights the local host and reachable Fabric peers
before installing on them in sequence. An unreachable peer stays pending while
the other hosts proceed. When the peer is reachable again, run the retry command
from its warning. It includes the resolved release tag or the original source
checkout. Each host upgrades independently, so a partial upgrade can leave
the fleet on different versions. Source upgrades need build tools on each
target and a stable checkout.

Install waits for active store locks to drain before an incompatible store
cut-over. Other installs can run alongside live lanes. Install swaps the
`provenant` link atomically and keeps release directories while a live supervisor
or provider still uses them. Later re-executions through
the link (settlement resume, tick, the peer agent) run the new release against the
live attempt's records. Install also restarts the peer and tick agents. When the
candidate's live-attempt record format differs from the installed one, install
warns on stderr and names every live attempt under the installed state
root (or warns that it could not inspect them). While a store cut-over is still
pending, install skips that enumeration because the old store may not support the
new query. Cut-over ids include their target schema version. The run cut-over
checks the SQLite schema and renames attempt artifacts from `handoff.*` to
`declaration.*` before the new release is swapped in; old artifact names are not
read after the cut-over. A run database at schema 17 migrates to 18; other
unsupported base versions are refused. The second lock scan follows a configurable
two-second settle interval, leaving a residual race if a legacy CLI pauses longer
between opening the store and taking `launcher.lock`. Ordinary opens keep the
active run-store schema until the cut-over. The candidate resolves symlinked
source ancestors before verifying the release.

If installation fails after stopping agents, the output names the stopped agents
and those that may still be running, prints the quoted state directory and asks
you to rerun the original install command with its original options (`--source`,
`--state-dir`, `--bin-dir`). Agents restart after a successful install.

`provenant upgrade --verify` then runs the bundled smoke graph (`--verify-host PEER`
places it on a peer; `--host` selects upgrade targets; repeatable `--set NAME=VALUE` overrides its parameters).
`--route` takes a tier alias, a `role=tier` map, or an exact `ADAPTER/ID` model
just like `run implement --model`; a short or full catalogue id is canonicalised
once and applied to every smoke node. Adding `--dry-run` previews it without
upgrading.
The preview runs the currently installed binary's own `run smoke --explain`, not
the candidate, so it shows the graph shape and route resolution that binary
would launch; the candidate's graph is exercised only after it installs. It
passes the same writer branch and base as the real verify, so the previewed
writer starts from the fixture rather than falling back to the caller checkout.
The lifecycle creates one deterministic fixture under `domains.smoke.fixture_root`
(default `.local/state/provenant-smoke`, home-relative, owner-only) on every
target host; a home-relative fixture is one a peer can project as a cross-host
project, which a fixture in the system temporary directory never is. A
six-byte nonce names it; fixed author, committer and timestamps make the same
nonce yield the same two commits on any host, and a `.git/provenant-smoke.json`
marker lets the sweep remove only fixtures it owns. The fixture carries a nonce
line absent from the caller checkout and the bundled template, so a reader that
reconstructs an answer from source cannot pass. Its write node runs in a worktree
the verification creates on a branch of that fixture. On a peer the writer runs
in a worktree the peer creates in its own clone from a scratch branch supplied by
the launch's sourced default; pass `--branch B --base REF` to override it, while
a caller worktree path is refused. A remote reader builds the same fixture under
its own home through the `smoke_fixture` protocol, so a stale peer clone still
reads a valid tree; no caller path or staged bytes cross the wire. A peer below
`SMOKE_FIXTURE_PROTOCOL` yields an unverified result instead of a pass, and
`domains.smoke.unverified` chooses whether that fails the command. `diff_base`
defaults to the fixture head; a caller value must resolve inside the fixture.
The result reports five phases (fixture, launch, wait, status, cleanup) and the
effective values and sources of the `domains.smoke` keys. The fixture's host
binding is forgotten and its directory removed when verification ends, on
success, failure and refused launch, so the deleted fixture never
becomes a registered project. The human view leads with one status line per host
(`upgraded`, `verified` or `failed - reason`), the smoke host prints its graph
verdict instead of `run`/`wait`/`status` envelopes, and repeated
`native_capability_unavailable` notices collapse to a count; `--full` restores
every captured line. A failed `UPGRADE_FAILED` message names each failing host
once with its bounded reason. For a failed smoke, that reason names the graph
id, the node that actually failed (not the dependant whose `upstream_blocked`
note just says which node blocked it), that node's code and message, and a next
command `provenant status GRAPH` for the same graph. The smoke graph is
ephemeral — its scratch binding is removed at the end of verification, failure
included — so the command names the graph in the report; to reread live state,
re-run `provenant upgrade --verify` with the same host and settings. The
renderer drops human text when an error is set, so run
`provenant upgrade --verify --json` for the full per-host detail.
The smoke builds its own scratch checkout, so a verification run from outside a
Git checkout is not refused just for that reason. `provenant run smoke` by hand, from any checkout,
runs only the read-only
nodes on this host (the receipt names the skipped write node); add `--branch B
--base REF` or `--worktree PATH` to run the write node too. With `--host PEER`
the bundled smoke writer runs from a sourced scratch branch even without a
branch control.

### Bundled macOS app

Release packages carry a separate signed asset,
`provenant-apps-aarch64-apple-darwin.tar.gz`, built by the release workflow with
`apps/quota-menubar/bundle`. The shell installer downloads and verifies its
checksum, installs `Provenant Console.app` into `~/Applications`, migrates the
`dev.provenant.quota-menubar` LaunchAgent to the helper at
`Contents/MacOS/quota-menubar` and restarts it when it was running. The LaunchAgent
is the only launch path: once the installed app already runs that helper, install
also removes the old nested login-item app and its launchd registration, and
warns when it cannot. A kept app that predates the helper may still be launched
through the nested bundle, so install leaves it in place and `provenant check
install` warns (it never refuses) while a leftover remains. A new helper replaces
a live older instance at startup, so the upgraded binary takes over from the old
process. `provenant upgrade` and `provenant install`
report the installed app's `CFBundleShortVersionString`; when it trails the CLI
they say `app is behind CLI`, and `provenant hosts doctor` repeats that advisory.
A source build (`--source`) has no signed app asset, so install and upgrade warn
and leave the existing app in place rather than refusing the CLI installation.
A missing asset, bad checksum or damaged archive is likewise a warning: the CLI
is still installed and the previous app is left untouched. On an upgrade a
failure while swapping or restarting the app is also a warning: the CLI stays
installed and the next `provenant upgrade` resumes the app refresh. A direct
install still refuses when it cannot complete the app swap.

Set `PROVENANT_APPS_DIR` to an absolute directory to keep the app somewhere
other than `~/Applications`; install, upgrade, doctor and the installer all
honour it. LaunchServices opens the console by bundle identifier regardless of
the directory. When the directory moves, the installer warns if a bundle is
still in `~/Applications`: it never removes the old bundle without the owner's
say-so, but a leftover can still be launched and may be stale.

### Test a candidate binary

When a release changes a persisted schema, add its previous shape to the
[upgrade corpus](../../tools/front-door/tests/upgrade-corpus/v2.4.1/README.md) and
exercise it in the macOS release smoke.

CI's macOS release smoke keeps a checked package in the
`candidate-release-<workflow SHA>` artifact for seven days. Verify its checksum,
commit, tree and platform metadata against the intended candidate before
extracting it. The smoke build disables LTO; the published release is the install
target.

Run an uninstalled candidate only with its own `--state-dir` and `PROVENANT_ROOT`
set to its checkout. A candidate can change persisted state, so never point it at
an installed binary's state. `install --source DIR --upgrade-preflight` is
read-only and safe on real state.

## Build a staged release

Only for `--source` installs and candidate releases. Build outside a Fabric lane
into a fresh absolute output directory outside every checkout (its parent must
exist), and never build into an attempt's scratch.

```sh
cd tools/front-door
export CARGO_TARGET_DIR="$(mktemp -d)/cargo-target"
export RUSTC_WRAPPER=.cargo/rustc-wrapper.sh    # reproducible path remapping
RELEASE="$(mktemp -d)/release"
cargo build --release --locked --bin provenant
cargo run --locked --bin package-release -- --out "$RELEASE"
unset CARGO_TARGET_DIR RUSTC_WRAPPER
```

The packager refuses an existing output directory, asset drift, or a binary whose
embedded source digest differs from the current source, so rebuild after any
source change. `--binary PATH` packages another build.

## Uninstall

```sh
provenant --state-dir "$STATE" uninstall --harness claude
```

This removes only entries that still match the receipt, never recursively, and
keeps state and release assets. With `CLAUDE_CONFIG_DIR` or `CODEX_HOME` set it
removes that directory's target only. Removing the last target also stops the
LaunchAgents or timer; a modified plist or unit is kept and reported, and a failed
bootout keeps the plist for a retry.

If the home or state root moved since install, uninstall reports
`relocated_stale_entry` (and `state_root_moved`) and never touches the old paths.
Finish by hand: `launchctl bootout gui/$UID/dev.provenant.peer`, move the old peer
plist aside, delete links under `~/.local/bin`, the harness skills directories and
instruction links that point into the old state root, then rerun
`install --adopt-existing`.

## Receipt recovery

A receipt that fails to decode reports a reinstall error. Move
`<state>/install/receipt.json` aside, preview, and reapply `install`; exact existing
files and links are no-ops. Links into another release conflict: remove those
binary, skill and instruction links first. Use `--adopt-existing` for a regular
executable that must be replaced.
