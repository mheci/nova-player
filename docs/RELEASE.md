# Release process

Nova Player releases are built and published by
`.github/workflows/release.yml`. The version source of truth is `Cargo.toml`
(`version = "0.1.0"`). A release tag must match it: `v0.1.0`, or a
pre-release such as `v0.1.0-rc.1`.

The first automated stable release is **v0.2.0**:
<https://github.com/mheci/nova-player/releases/tag/v0.2.0>.

## One-click stable release (recommended)

Everything can be done from the Actions tab:

1. Open **Actions -> Release -> Run workflow**.
2. Select `bump`: `patch`, `minor` or `major`, or set an explicit `version`
   such as `0.2.0`.
3. Leave `tag` blank, set `dry_run` **off**, `draft` **off** and
   `prerelease` **off**.
4. Run the workflow.

The read-only `build` job edits `Cargo.toml` and `Cargo.lock` in the runner,
verifies and tests the bumped tree, builds the Setup and portable ZIP, writes
checksums and uploads the artifacts. The write-only `publish` job then commits
`Release vX.Y.Z`, creates the annotated tag, pushes the commit and tag, and
publishes the stable GitHub Release. Nothing is committed or tagged if
verification, tests or packaging fail. The default dry run is the safe way to
inspect the new version and artifacts first: the `publish` job is skipped
entirely.

The `publish` job pushes the bump commit directly to the branch it was
dispatched from (normally `main`). Branch protection that forbids direct pushes
will block the commit/tag step; the artifact upload still succeeds, but no
release is published. Use a tag push or a ruleset that allows the release bot
in that case.

## Automated release (tag push)

A manually pushed tag follows the same verification/build/publish path without
editing the version:

1. Make sure `Cargo.toml` already contains the intended version.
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

The `build` job has `contents: read` and the `publish` job has
`contents: write`; both use the repository's built-in `GITHUB_TOKEN`, not a
stored secret. Checkouts use `persist-credentials: false`; the publish job
authenticates git through `gh auth setup-git`. Only the build step that invokes
the vendor fetch receives the read-only token, and the fetch script sends it
only to the exact HTTPS host `api.github.com`, never to Gyan,
raw.githubusercontent.com or release-asset downloads.

## Manual release / dry run

Run **Release** from the Actions tab (`workflow_dispatch`):

| Input | Meaning |
| --- | --- |
| `bump` | `none`, `patch`, `minor` or `major` for a manual release |
| `version` | Explicit version such as `0.2.0`; overrides `bump` |
| `tag` | Blank means `v<resolved version>` |
| `draft` | Keep the GitHub Release unpublished (default `true`) |
| `prerelease` | Mark it as a pre-release |
| `dry_run` | Build and checksum only; do not commit, tag or create/edit a release (default `true`) |

The default manual run is a safe dry run: it produces the same artifacts and
checksums and uploads them to the workflow run. With a bump, `Cargo.toml` and
`Cargo.lock` are changed only in the runner and are not committed. Uncheck
`dry_run` to create/publish a release; keep `draft` on for review first.

Re-running a tag release is idempotent: an existing release is edited to the
requested draft/pre-release state and its assets are replaced with `--clobber`.

Re-running a one-click release after a partial failure is safest with an
explicit `version` equal to the version being published. The publish job
fetches origin first and reuses an already-pushed tag or a prior
`Release vX.Y.Z` commit instead of duplicating it, but a re-run with
`bump=patch` after the bump commit was pushed computes the next patch. A
non-fast-forward branch still fails; integrate the intervening commit first and
retry with an explicit version.

## Artifacts

| Artifact | Contents |
| --- | --- |
| `NovaPlayer-Setup-<version>.exe` | Inno Setup installer; optional bundled tools under `tools\` |
| `NovaPlayer-<version>.zip` | Portable app, docs and assets; no bundled runtime tools |
| `SHA256SUMS.txt` | SHA256 of the Setup and portable ZIP |

For a prerelease such as `v0.3.0-rc.1`, the tag, release title and both artifact
names keep the full SemVer. Inno Setup needs a numeric version for
`VersionInfoVersion`, so `build-installer.ps1` derives `0.3.0` as `AppVersion`
and passes the full SemVer as `AppVersionFull`.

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
