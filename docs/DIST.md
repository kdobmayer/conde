# conde distribution

A teammate gets conde with one install line, then `conde login`, which also sets the machine up:

```sh
curl -fsSL https://conde.cloud/install.sh | bash          # macOS, Linux
irm https://conde.cloud/install.ps1 | iex                  # Windows (PowerShell)
conde login --server https://<workspace>.conde.cloud
```

`install.sh` puts the binary in `~/.local/bin`; `install.ps1` puts `conde.exe` in
`%USERPROFILE%\.conde\bin` and adds that directory to the user PATH. Both read `CONDE_VERSION` (a
release, default the one `latest` names), `CONDE_INSTALL_DIR` and `CONDE_DIST_BASE_URL`, check the
binary against its `SHA256SUMS` line, run it once, and print the same `Next:` lines. `conde update`
reads the same files.

## Files

Clients and installers read releases from `https://conde.cloud/dist`, the default base. The
conde.cloud Pages site answers `/dist/<path>` with a 302 to the same path in the public blob
container `dist` of the storage account `stconde` (`site/public/_redirects`), so a move of the files
changes that one rule and never an installed client. Base URL of the container itself:
`https://stconde.blob.core.windows.net/dist`.

| File | Content |
|------|---------|
| `latest` | one line, the current release (`v0.5.4`) |
| `install.sh`, `install.ps1` | the installers, as `dist/` in this repo; both `text/plain; charset=utf-8` (`irm \| iex` reads install.ps1 as text) |
| `v<version>/conde-darwin-arm64`, `conde-darwin-x86_64` | macOS binaries (Apple silicon, Intel) |
| `v<version>/conde-linux-x86_64`, `conde-linux-arm64` | the static Linux binaries (musl; x86_64 and arm64) |
| `v<version>/conde-windows-x86_64.exe` | the Windows x64 binary (MSVC, C runtime linked statically, so no Visual C++ redistributable is needed) |
| `v<version>/SHA256SUMS` | the integrity contract: one `sha256sum` line per binary; an installer refuses a mismatch, a missing line or a missing file |

`latest` and the installers are written with `Cache-Control: no-store`. A published version is never
overwritten: the publish job refuses a version whose `SHA256SUMS` exists.

https://conde.cloud serves `/install.sh` and `/install.ps1` from `dist/` (the site build inlines
them; `site.yml` deploys on a change).

## Server routes (for the server owner)

A workspace server serves no release files itself. It answers three public, unauthenticated routes
with a redirect to the release address, outside `/v1`:

| Request | Response |
|---------|----------|
| `GET` or `HEAD /install.sh` | `302 Location: $CONDE_DIST_BASE_URL/install.sh` |
| `GET` or `HEAD /install.ps1` | `302 Location: $CONDE_DIST_BASE_URL/install.ps1` |
| `GET` or `HEAD /dist/<file>` | `302 Location: $CONDE_DIST_BASE_URL/<file>` |

- `CONDE_DIST_BASE_URL` is the release address, `https://conde.cloud/dist` (no trailing slash; the
  chart's `distBaseUrl`, the dakai server's `infra/terraform/main.tf`). When it is
  unset, the routes answer 404.
- `<file>` must match `^[A-Za-z0-9][A-Za-z0-9._-]*$` (one path segment, no `..`, no slash, no query
  passed through); anything else is 404. The server does not check that the file exists.
- The redirect carries `Cache-Control: no-store`, so a new `latest` is seen at once.

## Release

`.github/workflows/release.yml` runs on a `v*` tag and on manual dispatch (which builds and tests
only). A tag must equal `v` plus the version in `crates/conde/Cargo.toml`. It builds the two macOS
targets on `macos-15`, the musl Linux target with `cargo zigbuild` on `ubuntu-24.04`, and
`x86_64-pc-windows-msvc` on `windows-2025`; each native binary must print this build's commit and
date, and on macOS the identity probe runs (a daemon on a temporary socket, `whoami` as the human,
a refusal under a process named `claude`). The Windows build steps are the ones `ci.yml`'s
`windows-install` job runs before it installs that binary with `install.ps1` from a local copy of
the release layout, upgrades it, and runs `conde setup` and `conde doctor` with it; a test
(`crates/conde/tests/dist_files.rs`) keeps the two identical.

The `publish` job runs in the `image` environment (the one whose GitHub OIDC identity Azure trusts;
v* tags only), checks every binary against its sha256, writes `SHA256SUMS`, logs in to Azure and
uploads `v<version>/` to `stconde/dist`, then `latest`, `install.sh` and `install.ps1`. The server
image is built and recorded by the `image` and `promote` jobs (see `docs/DEPLOY.md`).

`dist/release.sh` is the local, Linux-only path: it builds the musl binary into
`dist/out/v<version>/` with `SHA256SUMS`, plus `latest` and both installers in `dist/out/`, laid
out like the container, using `cargo-zigbuild` or `cross` when installed, else plain cargo when the
musl standard library and a C compiler for it exist (rusqlite compiles SQLite from C).

## Windows notes

- The bridge is the scheduled task `conde` (`conde setup` registers it with `schtasks /Create /XML`
  from `%USERPROFILE%\.conde\conde-task.xml`): `conde daemon` at the user's logon, in the desktop
  session, no time limit, restarted on failure. No administrator rights are needed.
- A running `conde.exe` cannot be replaced but can be renamed: `install.ps1` and `conde update` move
  it aside to `conde.exe.<id>.old`, put the new binary in its place, and remove the old copies on
  their next run once nothing runs them.
- The local board and the bridge log are in `%USERPROFILE%\.conde\data`, the board files and
  secrets in `%USERPROFILE%\.conde\config` (owner-only DACL), and the CLI reaches the bridge over
  the named pipe `\\.\pipe\conde-<user>`.
- Nothing lives under `AppData`: a packaged (MSIX) app such as the Claude desktop app redirects new
  files its shells create there to a private per-package copy that the bridge, outside the package,
  never sees. Releases up to 0.5.17 used `%LOCALAPPDATA%\conde\bin`, `%APPDATA%\conde` and
  `%LOCALAPPDATA%\conde\data`; only the bridge of a later release moves them, at its start while no
  other bridge holds the pipe (`paths::first_run_moves`): the config directory file by file, the
  data directory and the task file by one rename (never copied, so a database is never copied
  open; on another volume it stays). A location whose move is pending stays in use
  (`paths::in_use`), and a binary still running from the
  old `bin` (the bridge after an update from 0.5.17, or `conde update` and `conde setup` run from
  there) copies itself to the new one, swaps the user PATH entry and rewrites the task and the MCP
  entries (`setup::adopt_home_bin`, `setup::set_up_moved`).

## macOS notes

- `curl` sets no `com.apple.quarantine` attribute, so Gatekeeper does not
  check a binary installed by `install.sh`. A binary downloaded with a browser
  carries the attribute and macOS refuses to open it ("cannot be opened because
  the developer cannot be verified"). Clear it with
  `xattr -d com.apple.quarantine ~/.local/bin/conde`.
- Apple silicon runs only signed code. The Rust linker ad-hoc signs arm64
  binaries, which is enough for a binary without the quarantine attribute. If
  the shell prints `killed: 9` at start, re-sign it ad hoc:
  `codesign --sign - --force ~/.local/bin/conde`.
- The binaries are not Developer ID signed or notarized. That is needed only
  for browser downloads without the `xattr` step.
- `conde setup` writes a launchd user agent
  `~/Library/LaunchAgents/space.nativeai.conde.plist` (RunAtLoad, KeepAlive,
  logs in `~/Library/Logs/conde/conde.log`). It loads the agent with
  `launchctl bootstrap gui/$UID`. The agent's environment pins `PATH` and
  `CONDE_SOCK` to the values of the shell that ran setup. A launchd agent need
  not see the shell's `$TMPDIR`, which the default socket path depends on.
  Rerun `conde setup` after you move the binary.
