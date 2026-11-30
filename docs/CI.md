# Continuous integration and release automation

Nova Player is Windows-only (`src/lib.rs` is `#![cfg(windows)]`), so every job
runs on `windows-latest`. All workflows use `actions/checkout@v4`,
`actions/cache@v4`, `actions/upload-artifact@v4` and
`dtolnay/rust-toolchain@stable`.

| Workflow | Trigger | Purpose |
| --- | --- | --- |
| `CI` (`ci.yml`) | push to `main`/`master`, pull request, manual | fmt, check, clippy, debug + release tests, unsigned EXE artifact |
| `Release` (`release.yml`) | push of a `v*` tag, manual | full verification, Setup + portable ZIP + checksums, GitHub Release |
| `Package (manual)` (`package.yml`) | manual only | portable ZIP via `tools/build.ps1 -SkipTests` for debugging packaging |
| `Installer (manual)` (`installer.yml`) | manual only | Setup via `tools/build-installer.ps1 -SkipTests` for debugging the installer |

`CI` and `Package` use `contents: read`. `Release` uses `contents: write`
because it creates or updates a GitHub Release. `Installer` is read-only and
uploads its artifacts to the workflow run. `Release` never cancels an
in-progress publish (`cancel-in-progress: false`); the CI and manual debugging
workflows do cancel superseded runs.

## ci.yml

| Job | Commands | Notes |
| --- | --- | --- |
| `lint` | `cargo fmt --all -- --check`, `cargo check --locked --all-targets`, `cargo clippy --locked --all-targets -- -D warnings` | One runner; all three must pass. |
| `test` | `cargo test --locked` and `cargo test --locked --release` | 2-job matrix (`debug`, `release`), `fail-fast: false`. |
| `release` | `cargo build --locked --release`, upload `target/release/nova-player.exe` | After lint and tests. Artifact `nova-player-windows-x64`, 14 days. |

Cargo registry, git checkouts and `target/` are cached, keyed on
`hashFiles('**/Cargo.lock')` with a per-job prefix.

## release.yml

Triggered by a tag matching `v*`, or by `workflow_dispatch` with `bump`,
`version`, `tag`, `draft`, `prerelease` and `dry_run` inputs. The default
manual run is a dry run.

1. **Prepare version** reads `Cargo.toml`, applies an explicit `version` or a
   `patch`/`minor`/`major` bump, updates `Cargo.toml` and `Cargo.lock`, derives
   the tag, and rejects a tag that does not match the version. A bump uses
   exactly `v<version>` and refuses to reuse an existing tag. On a tag push the
   manifest version is the source of truth.
2. **Verify** runs `cargo fmt --check`, `cargo check --locked --all-targets`,
   `cargo clippy --locked --all-targets -- -D warnings`,
   `cargo test --locked` and `cargo test --locked --release` against the bumped
   tree.
3. **Build** runs `tools\build-installer.ps1 -SkipTests`. That script fetches
   the pinned vendor tools, builds the release EXE, stages the portable ZIP and
   compiles the Inno Setup installer.
4. **Checksums** writes `dist\SHA256SUMS.txt` for the Setup and ZIP.
5. **Upload** stores Setup, ZIP and checksums as a 30-day workflow artifact.
6. **Commit/tag** (only for a non-dry bump) commits `Cargo.toml` and
   `Cargo.lock`, creates the annotated tag, pushes the branch and tag, and
   records the new commit SHA as the release target.
7. **Publish** (skipped in a dry run) creates the release with generated notes
   or edits/uploads to an existing release with `--clobber`, targeting the
   recorded commit.

A dry-run bump edits the files only in the runner, so the same version can be
built again. A tag push does not edit files or commit.

The Setup and portable ZIP are unsigned. Publishing does not sign, notarize or
upload a source archive; SmartScreen caveats and third-party licensing are in
[INSTALLER.md](INSTALLER.md) and [THIRD-PARTY.md](THIRD-PARTY.md).

### Vendor cache and API limits

`release.yml` and `installer.yml` cache `vendor/` keyed on
`tools/fetch-vendor-tools.ps1`. The fetch script verifies upstream release
digests, SHA2-256SUMS, x64 PE headers and license files. It uses
`GITHUB_TOKEN` for GitHub API calls when present; the token is sent only to
`*.github.com`, never to Gyan or binary download hosts. A cold cache needs
network access; a valid cache is reused without it.

### Release artifacts

| Name | Lifetime |
| --- | --- |
| `nova-player-release-<tag>` workflow artifact | 30 days |
| GitHub Release assets | until the release/tag is removed |

## Local equivalents

```powershell
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --release
cargo build --locked --release
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipTests
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipTests
```

`build.ps1` requires FFmpeg and ffprobe. `build-installer.ps1` also requires
Inno Setup 6 and downloads the verified vendor tools on the first run.

## Known limitations

- **No GUI/display tests.** Live QA needs a focused DISPLAY2 desktop; it is
  suspended for hosted runners. CI covers headless tests only.
- **No signing.** The release is unsigned; do not treat hashes as a publisher
  identity check.
- **No MSRV job.** `rust-version = "1.95"` is documented; CI follows stable.
- **No per-machine install test.** The installer workflow builds the Setup but
  does not run it; the silent per-user install/uninstall evidence is recorded in
  [INSTALLER.md](INSTALLER.md).
- **Pre-release tags** must use a `vMAJOR.MINOR.PATCH-<suffix>` shape; they are
  automatically marked as pre-releases on a tag push.
- **Direct-push protection** can block the one-click bump commit/tag. The
  workflow needs permission to push the release commit and tag to the selected
  branch; otherwise use a tag push or allow the release bot in the ruleset.
- **One-click stable release** is `bump=patch|minor|major`, `dry_run=false`,
  `draft=false`, `prerelease=false`; no local version edit, commit or tag is
  required.
