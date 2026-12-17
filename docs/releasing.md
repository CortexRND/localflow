# Releasing LocalFlow v0.2.7

LocalFlow is a pure-Rust application across macOS, Linux, and Windows. Every
platform package ships the native GPUI desktop app (`lf-desktop`, built with
`--features runtime`) bundled with the native `lf` CLI and `localflow-mcp`
stdio MCP server alongside the Sherpa-ONNX / ONNX Runtime shared libraries.

- **macOS:** `install.sh` installs the prebuilt, ad-hoc signed
  `LocalFlow-<ver>-macos-arm64.tar.gz` or `LocalFlow-<ver>-macos-x86_64.tar.gz`
  as `~/Applications/LocalFlow.app` (`com.cortexrnd.localflow.app`,
  `LocalFlowRuntime=rust`), checked against the release's `SHA256SUMS`.
  Building `lf-desktop` on macOS needs full Xcode (`xcrun metal`), which
  Command Line Tools don't include, so the release ships the prebuilt app.
  Requires macOS 13.0 or later.
- **Linux (`x86_64`):** `install.sh` downloads
  `LocalFlow-Preview-<ver>-linux-x86_64.tar.gz`, verifies it against
  `SHA256SUMS-gpui-preview` and `MANIFEST.json`, installs into
  `~/.local/share/localflow-preview`, symlinks `lf-desktop`, `lf`,
  `localflow-mcp`, and `localflow-preview` into `~/.local/bin`, and writes
  `~/.local/share/applications/localflow.desktop`.
- **Windows (`x86_64`):** `install.ps1` downloads
  `LocalFlow-Preview-<ver>-windows-x86_64.zip`, verifies it against
  `SHA256SUMS-gpui-preview` and `MANIFEST.json`, installs into
  `%LOCALAPPDATA%\Programs\LocalFlow`, adds it to user `PATH`, and creates the
  Start Menu shortcut.

Both the legacy Python runtime and the AppKit `lf-hub` app have been retired.
`LOCALFLOW_RUNTIME` accepts only `rust` (the default) and `LOCALFLOW_UI`
accepts only `gpui` (the default); any other value exits with status 2 before
touching anything on disk.

An upgrade keeps the previous app (and login-agent plist on macOS) in
`~/.localflow/app-backup/`. `bash ~/.localflow/app/install.sh --rollback` swaps
the backup back in. Existing configuration, history, and notes under
`~/.localflow` remain compatible.

## How default installs are verified

Without `LOCALFLOW_REF`, `install.sh` downloads `localflow-<ver>.tar.gz` from
the pinned release and refuses to unpack it unless it matches the release's
`SHA256SUMS`. Fresh installs, earlier archive installs, and earlier managed git
checkouts are all handled safely: the existing directory is replaced only after
verification succeeds, and a failed download or checksum leaves it untouched. A
replaced checkout whose `.git` is a directory is never deleted: it is renamed
intact to a sibling `<name>.git-backup-<YYYYmmdd-HHMMSS>-<pid>` directory and
the installer prints the exact path. A destination whose `.git` is a file (a
linked git worktree or submodule) is refused before anything is downloaded or
moved. A destination that is not recognisably a LocalFlow install is refused,
never overwritten.

Running `install.sh` from inside a developer checkout builds from that checkout;
`LOCALFLOW_REF` remains an explicitly unverified git/codeload override.

The prebuilt app archives use the same trust model: `SHA256SUMS` covers the
macOS archives (`LocalFlow-<ver>-macos-*.tar.gz`), and
`SHA256SUMS-gpui-preview` covers the Linux and Windows archives. A local build
can be installed with `LOCALFLOW_APP_ARCHIVE=<absolute path>` and its sibling
`.sha256` (or `-Archive` / `-Sha256` in `install.ps1`); the installer reports
such an install as not release-verified.

## README installer checksums

The README one-liners download `install.sh` and `install.ps1` from the release
tag and compare them with SHA-256 digests written in the README. Those digests
must be the SHA-256 of the installer files on the release branch, because those
are the exact bytes the tag will publish. Regenerate them after **every** change
to either installer, before tagging:

```sh
shasum -a 256 install.sh                    # lowercase digest for the install.sh lines
shasum -a 256 install.ps1 | tr a-f A-F      # uppercase digest for the install.ps1 line
```

`tests/test_release_default.py` hashes the working-tree installers and fails if
any README one-liner carries a different digest or points at a tag other than
the current version.

## Version bumps and the standalone desktop lock

`rust/lf-desktop` is a standalone Cargo workspace with its own
`rust/lf-desktop/Cargo.lock`. It depends on `lf-core`, `lf-ui`, `lf-providers`,
and `lf-audio` (and transitively other local crates) by path, so bumping
`[workspace.package] version` in `rust/Cargo.toml`, or any local crate's own
version, leaves that lock stale. After every such bump, refresh it without
upgrading third-party crates:

```sh
cargo metadata --manifest-path rust/lf-desktop/Cargo.toml --format-version 1 >/dev/null
git diff rust/lf-desktop/Cargo.lock   # expect only local path package versions to change
```

`lf-desktop` keeps its own `version` in `rust/lf-desktop/Cargo.toml`; it is not
inherited from the root workspace. `tests/test_release_default.py` fails if any
source-less (path) package in the desktop lock differs from its manifest version.

**Before tagging a new release `vX.Y.Z`**, align every version with the tag,
then refresh the desktop lock as above:

1. Set `version = "X.Y.Z"` in `rust/Cargo.toml` (`[workspace.package]`) and in
   `rust/lf-desktop/Cargo.toml` (`[package]`).
2. Set `LOCALFLOW_RELEASE="vX.Y.Z"` in `install.sh`,
   `$LocalflowRelease = 'vX.Y.Z'` in `install.ps1`, and
   `PREVIEW_RELEASE="vX.Y.Z"` in `scripts/install_gpui_preview.sh`.
3. Update the tag and SHA-256 digests in `README.md`.
4. Run the `cargo metadata` refresh above and commit the updated
   `rust/lf-desktop/Cargo.lock`.

Otherwise the tag's publishing fails closed: `scripts/release-assets.sh`,
`scripts/mac_app_assets.sh`, and `scripts/gpui_preview_assets.sh` refuse a tag
that doesn't match `rust/Cargo.toml` or `rust/lf-desktop/Cargo.toml`.

**Tag promptly after merging.** The README one-liners download `install.sh` and
`install.ps1` from the new tag (`…/vX.Y.Z/install.sh`). Until the tag is pushed
and its release is published, the one-liner fails (404) for everyone who copies
it from the default branch.

## Tag-triggered assets

After the release branch is merged, a maintainer can tag its commit and push:

```sh
git tag v0.2.7
git push origin v0.2.7
```

The **Mac installer** workflow (`.github/workflows/mac-installer.yml`) runs on
`v*` tag pushes, in three jobs:

1. `build` (`macos-latest`) builds and validates `LocalFlow-Installer.dmg` and
   uploads it, with `Install LocalFlow.cmd`, as workflow artifacts.
2. `gpui-package` (tags and manual runs only, never pull requests) calls
   `.github/workflows/gpui-package.yml`, which builds and verifies the native
   packages (bundling `lf-desktop`, `lf`, and `localflow-mcp`) on
   `macos-latest` (arm64), `macos-15-intel` (x86_64), `ubuntu-22.04`, and
   `windows-latest`.
3. `release` (tag pushes only, never a manual run; the only job with a write
   token) needs **both** `build` and `gpui-package`, stages and verifies every
   asset before creating the release as a draft, uploads every asset in one
   `gh release upload`, and publishes it last with `gh release edit --draft=false`.

The release holds seven files under `SHA256SUMS`:

- `Install.LocalFlow.cmd`
- `localflow-0.2.7.tar.gz`
- `localflow-0.2.7.zip`
- `LocalFlow-Installer.dmg`
- `LocalFlow-0.2.7-macos-arm64.tar.gz`
- `LocalFlow-0.2.7-macos-x86_64.tar.gz`
- `SHA256SUMS` (exactly the six files above, by their uploaded names)

and three files for Linux and Windows under `SHA256SUMS-gpui-preview`:

- `LocalFlow-Preview-0.2.7-linux-x86_64.tar.gz`
- `LocalFlow-Preview-0.2.7-windows-x86_64.zip`
- `SHA256SUMS-gpui-preview` (exactly those two)

The source archives are reproducible and the tag version must match
`rust/Cargo.toml` (`[workspace.package]`) and `rust/lf-desktop/Cargo.toml`
(`[package]`). No tag or release is published just by pushing a branch.
Before announcing the release, confirm that the published
`raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.sh` and
`install.ps1` hash to the README digests.

**Dry run first.** Start **Mac installer** with `workflow_dispatch` on the
release branch before tagging. It builds and validates the DMG and runs every
`gpui-package.yml` leg, while the `release` job runs only for a tag push.

### macOS DMG note for release notes

`--generate-notes` does not explain the unsigned DMG, so add this to the
release notes:

> **macOS:** `LocalFlow-Installer.dmg` is unsigned and not notarized. On macOS
> 15 and later (including macOS 26), opening it may say the DMG "is damaged and
> can't be opened", offering only **Cancel** and **Move to Trash**. Click
> **Cancel**, not **Move to Trash**. Privacy & Security has no **Open Anyway**
> for this dialog. Either use the verified one-line Terminal install from the
> README (recommended), or remove the quarantine from the DMG downloaded from
> this release and open it again:
> `xattr -d com.apple.quarantine ~/Downloads/LocalFlow-Installer.dmg`.
> After the DMG opens, allow **Install LocalFlow** and the app under System
> Settings > Privacy & Security > **Open Anyway**, as described in the [installation guide](https://github.com/CortexRND/localflow/blob/main/docs/installation.md).

For a manual release, check out the tag in a clean checkout on a Mac, place the
`localflow-app-macos-*` artifacts in `dist/mac-app-artifacts/` and
`gpui-preview-*` artifacts in `dist/gpui-preview-artifacts/`, then run:

```sh
git checkout v0.2.7 &&
bash scripts/build_mac_installer.sh &&
bash scripts/release-assets.sh v0.2.7 &&
cp dist/LocalFlow-Installer.dmg dist/release/LocalFlow-Installer.dmg &&
cp "packaging/windows/Install LocalFlow.cmd" dist/release/Install.LocalFlow.cmd &&
(cd dist/release && shasum -a 256 LocalFlow-Installer.dmg Install.LocalFlow.cmd >> SHA256SUMS) &&
bash scripts/mac_app_assets.sh v0.2.7 dist/mac-app-artifacts dist/mac-app-release &&
cp dist/mac-app-release/* dist/release/ &&
(cd dist/release && shasum -a 256 LocalFlow-0.2.7-macos-arm64.tar.gz LocalFlow-0.2.7-macos-x86_64.tar.gz >> SHA256SUMS) &&
(cd dist/release && shasum -a 256 -c SHA256SUMS) &&
bash scripts/gpui_preview_assets.sh v0.2.7 dist/gpui-preview-artifacts dist/gpui-preview-release &&
cp dist/gpui-preview-release/* dist/release/ &&
gh release create v0.2.7 --verify-tag --generate-notes --draft &&
gh release upload v0.2.7 dist/release/* &&
gh release edit v0.2.7 --draft=false
```
