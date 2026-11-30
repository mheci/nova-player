# Release process

Nova Player releases are built and published by
`.github/workflows/release.yml`. The version source of truth is `Cargo.toml`
(`version = "0.1.0"`). A release tag must match it: `v0.1.0`, or a
pre-release such as `v0.1.0-rc.1`.

## Automated release (tag push)

1. Bump `version` in `Cargo.toml` and refresh user-facing docs.
2. Commit and push `main`; wait for CI to stay green.
3. Create and push the tag:

```powershell
git tag v0.1.0
git push origin v0.1.0
```

The Release workflow then:

- verifies `fmt`, `check`, `clippy -D warnings`, debug tests and release tests
  with the locked dependency graph;
- fetches and verifies the bundled FFmpeg, mpv, yt-dlp and rqbit tools;
- builds `NovaPlayer-Setup-<version>.exe` and `NovaPlayer-<version>.zip`;
- writes `SHA256SUMS.txt`;
- uploads all three as a 30-day workflow artifact;
- creates or updates the GitHub Release with generated notes and the assets.

Tag pushes publish immediately. A tag with a suffix (`v0.1.0-rc.1`) is marked
as a pre-release. Tags that do not match `Cargo.toml` fail before the build.

The workflow has `contents: write`; it uses the repository's built-in
`GITHUB_TOKEN`, not a stored secret. It also passes that token to the vendor
fetch so authenticated GitHub API calls do not hit anonymous rate limits; the
token is sent only to GitHub hosts, never to Gyan or release-asset downloads.

## Manual release / dry run

Run **Release** from the Actions tab (`workflow_dispatch`):

| Input | Meaning |
| --- | --- |
| `tag` | Blank means `v<Cargo.toml version>` |
| `draft` | Keep the GitHub Release unpublished (default `true`) |
| `prerelease` | Mark it as a pre-release |
| `dry_run` | Build and checksum only; do not create or edit a release (default `true`) |

The default manual run is a safe dry run: it produces the same artifacts and
checksums and uploads them to the workflow run. Uncheck `dry_run` to create a
draft release, then publish it from GitHub after review.

Re-running a tag release is idempotent: an existing release is edited to the
requested draft/pre-release state and its assets are replaced with `--clobber`.

## Artifacts

| Artifact | Contents |
| --- | --- |
| `NovaPlayer-Setup-<version>.exe` | Inno Setup installer; optional bundled tools under `tools\` |
| `NovaPlayer-<version>.zip` | Portable app, docs and assets; no bundled runtime tools |
| `SHA256SUMS.txt` | SHA256 of the Setup and portable ZIP |

The Setup is unsigned. Windows SmartScreen may warn about an unknown
publisher; a hash proves integrity, not publisher identity. The portable ZIP
is also unsigned and has no installer. Keep `SHA256SUMS.txt` with every
published release and never replace an asset after hashing it.

## Local equivalent

```powershell
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --release
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipTests
```

`build-installer.ps1` also stages the portable ZIP. It needs FFmpeg/ffprobe,
Inno Setup 6 and network access on the first vendor fetch; the workflow installs
the first two on the disposable runner and caches `vendor\` between runs.

## Verified snapshot

The last end-to-end installer test is recorded in
[INSTALLER.md](INSTALLER.md): silent install/uninstall, bundled `rqbit.exe`
hash, launched installed EXE, and magnet streaming. Treat those values as a
snapshot of one build, not as constants for future releases.

## Rollback

Close Nova first (the EXE is file-locked). Back up
`%APPDATA%\nova-player\settings.json`; settings are shared between versions and
there is no downgrade conversion. Restore the previous release's ZIP or Setup,
verify its published SHA256, and run it. External FFmpeg/mpv/yt-dlp/rqbit
installations are unaffected.
