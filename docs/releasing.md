# Releasing LocalFlow v0.2.6

On macOS the installer's default app is the native GPUI app, `lf-desktop`,
installed as `~/Applications/LocalFlow.app` (bundle id
`com.cortexrnd.localflow.app`, `LocalFlowRuntime=rust`). It is not built on
the user's Mac: `install.sh` installs the prebuilt, ad-hoc signed
`LocalFlow-<ver>-macos-arm64.tar.gz` or `LocalFlow-<ver>-macos-x86_64.tar.gz`
from the release it is pinned to, checked against that release's `SHA256SUMS`
(see [How default installs are verified](#how-default-installs-are-verified)).
Building `lf-desktop` needs full Xcode (GPUI compiles its Metal shaders with
`xcrun metal`), which Command Line Tools don't include, so the release ships
the app instead. The app needs macOS 13.0 or later (higher if a bundled
library needs it; record the value from the first CI build). Rust does not create a
Python environment or download Python speech models; the app's setup wizard
downloads the selected models. Optional Ollama installation uses Homebrew.

`LOCALFLOW_UI=legacy bash install.sh` installs the previous macOS app instead:
the AppKit `lf-hub` (the app for screen-reader users, since GPUI has no
accessibility tree), built on the user's Mac as before. That path provisions
stable Rust with rustup (minimal profile), waits up to 30 minutes for Apple's
Command Line Tools dialog to finish, and installs missing CMake with Homebrew
(without Homebrew, install CMake from https://cmake.org/download/ first).
`LOCALFLOW_UI` accepts only `gpui` (the default) and `legacy`; any other value
stops the installer with `Invalid LOCALFLOW_UI: <v> (expected gpui or legacy).`
and exit status 2 before anything is installed.

An upgrade keeps the previous `LocalFlow.app` and its login-agent plist in
`~/.localflow/app-backup/` (with an old `LocalFlow Preview.app`, if the
installer moved one there). `bash ~/.localflow/app/install.sh --rollback` swaps
the backup back in.

To install the Python fallback on macOS, run
`LOCALFLOW_RUNTIME=python bash install.sh`. Linux and Windows retain Python by
default and are unchanged by this release. Existing configuration, history and
notes remain compatible: every app uses the same `~/.localflow` stores.

## How default installs are verified

Without `LOCALFLOW_REF`, `install.sh` always installs the release's
`localflow-<ver>.tar.gz`, whether or not git is available, and refuses to unpack
it unless it matches the release's `SHA256SUMS`. Fresh installs, earlier archive
installs and earlier managed git checkouts (from installers before v0.2.1) are
all handled the same way: the existing directory is replaced only after the
download verifies, its `.venv` is kept, and a failed download or checksum leaves
it untouched. A replaced checkout whose `.git` is a directory is never
deleted, even when it is clean: it is renamed intact to a sibling `<name>.git-backup-<YYYYmmdd-HHMMSS>-<pid>`
directory (for example `~/.localflow/app.git-backup-20261120-101500-4242`),
outside the temporary download directory, and the installer prints the exact
path. Uncommitted, staged and untracked files, unpushed commits, branches,
stashes, hooks and other git metadata therefore survive; only `.venv` moves to
the new install for reuse. The backup is a plain rename, so it needs no git. If
the swap fails, the previous directory and its `.venv` are restored and no
backup is left behind. A destination whose `.git` is a file (a linked git
worktree or submodule) is refused before anything is downloaded or moved:
renaming it would break the bookkeeping its parent repository keeps about it,
so its files, index, `.venv` and git metadata are left exactly as they were.
A destination that is not recognisably a LocalFlow install is
refused, never overwritten. Running `install.sh` from inside a developer
checkout installs that checkout as is; `LOCALFLOW_REF` remains an explicitly
unverified git/codeload override. With a usable git, a custom ref always uses
git, even over an existing archive install: it is cloned from
`LOCALFLOW_REPO_URL`, fetched and checked out in a sibling staging directory,
and swapped in (keeping `.venv`) only after every git step succeeds; a git
failure leaves the existing install untouched and never falls back to an
archive. Fresh and existing git installs alike always run
`git fetch origin <ref>` and `git checkout --detach FETCH_HEAD`, so the
requested ref is never satisfied by a stale local branch; `origin/<name>` and
`refs/remotes/origin/<name>` are fetched as origin's branch `<name>`, while
branch names, `refs/heads/<name>`, tags and full commit SHAs are fetched as
given. Codeload is used only when no usable git is found, with a warning.

The installer intentionally pins no git commit. The release tag is placed on
the merge commit of the release branch, and that commit contains `install.sh`;
a file cannot contain the hash of a commit that includes it, so the commit is
unknowable while the installer is written. The published v0.2.0 installer did
not verify Git checkouts; PR #59 subsequently pinned its already-published
commit. That post-release scheme cannot prepare a future release. A
fetched tag is never treated as the expected source either. The trust root is
the checksummed release archive.

The default macOS app uses the same trust file. `SHA256SUMS` lists both
`LocalFlow-<ver>-macos-*.tar.gz` archives next to the source archives, and
`install.sh` checks the archive for this Mac against it before it changes
anything on disk. `SHA256SUMS` comes from the same release, over the same
HTTPS origin as the archive, so this proves the archive is the one published
in that release; it does not prove who published it. The app's ad-hoc
signature carries no identity either (no Developer ID, no notarization). That
is the same strength as the source-archive check above. A local build can be
installed with `LOCALFLOW_APP_ARCHIVE=<absolute path to a LocalFlow-<ver>-macos-<arch>.tar.gz>`
and its sibling `.sha256`; the installer says such an install is not
release-verified.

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
`rust/lf-desktop/Cargo.lock`. It depends on `lf-core`, `lf-ui`, `lf-providers`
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

**Before tagging a new release `vX.Y.Z`**, also align the `lf-desktop`
versions with the tag, then refresh the desktop lock as above:

1. Set `version = "X.Y.Z"` in `rust/lf-desktop/Cargo.toml` (its own version,
   not inherited). This version names the macOS app archives
   (`LocalFlow-X.Y.Z-macos-<arch>.tar.gz`) and the Linux/Windows preview
   archives, and is the app's `CFBundleShortVersionString`. It must equal
   `install.sh`'s `LOCALFLOW_VERSION`, which picks the archive to download.
2. Set `PREVIEW_RELEASE="vX.Y.Z"` in `scripts/install_gpui_preview.sh`.
3. Run the `cargo metadata` refresh above and commit the updated
   `rust/lf-desktop/Cargo.lock`.

Otherwise the tag's publishing fails closed: `scripts/mac_app_assets.sh` and
`scripts/gpui_preview_assets.sh` refuse a tag that doesn't match
`rust/lf-desktop/Cargo.toml`'s version, and the archives are named after that
version. `tests/test_gpui_packaging.py` checks that `PREVIEW_RELEASE` matches
the desktop version, and `tests/test_release_default.py` checks the lock and the
release version.

**Tag promptly after merging.** The README one-liners download `install.sh`
from the new tag (`…/vX.Y.Z/install.sh`), and that tag's `install.sh`
downloads the new release's assets. Until the tag is pushed and its release
is published, the one-liner fails (404) for everyone who copies it from the
default branch. It fails closed and recovers by itself once the release
exists, but the gap should be short.

## Tag-triggered assets

After the release branch is merged, a maintainer can tag its commit and push:

```sh
git tag v0.2.6
git push origin v0.2.6
```

The **Mac installer** workflow (`.github/workflows/mac-installer.yml`) runs on
`v*` tag pushes, in three jobs:

1. `build` (`macos-latest`) builds and validates the DMG and uploads it, with
   `Install LocalFlow.cmd`, as workflow artifacts. It no longer touches the
   release.
2. `gpui-package` (tags and manual runs only, never pull requests) calls
   `.github/workflows/gpui-package.yml`, which builds and verifies the native
   `lf-desktop` packages on `macos-latest` (arm64), `macos-15-intel`
   (x86_64), `ubuntu-22.04` and `windows-latest`. The macOS legs build the
   default `LocalFlow.app` archives (artifacts `localflow-app-macos-arm64`,
   `localflow-app-macos-x86_64`) and smoke-test them through the real
   `install.sh` in a temporary `HOME` (`LOCALFLOW_APP_ARCHIVE`,
   `LOCALFLOW_SKIP_LAUNCHCTL=1`, `--no-launch`): an upgrade over a seeded
   `lf-hub` bundle and agent, the backup, `--rollback` in both directions,
   a reinstall and `--uninstall`. The Linux and Windows legs build the
   LocalFlow Preview packages (artifacts `gpui-preview-linux-x86_64`,
   `gpui-preview-windows-x86_64`).
3. `release` (tag pushes only, never a manual run; the only job with a
   write token) needs **both** `build` and `gpui-package`, so a
   failed leg on any platform blocks the whole release; nothing is uploaded
   for that tag. Its **Upload to release** step stages and checks every
   asset before the release exists, then creates the release as a draft
   (only if there is none for the tag yet; an existing release that is
   already published stops the job untouched), uploads every asset in one
   `gh release upload`, and publishes it last with `gh release edit
   --draft=false`. An existing draft release for the tag is reused as it is.

The release then holds seven files that `install.sh` trusts:

- `Install.LocalFlow.cmd` (the repository's `packaging/windows/Install LocalFlow.cmd`;
  GitHub replaces spaces in asset names with dots, so the workflow copies it to
  the dotted name and checksums that exact name)
- `localflow-0.2.6.tar.gz`
- `localflow-0.2.6.zip`
- `LocalFlow-Installer.dmg`
- `LocalFlow-0.2.6-macos-arm64.tar.gz` (the default macOS app, `LocalFlow.app`)
- `LocalFlow-0.2.6-macos-x86_64.tar.gz` (the same for Intel Macs)
- `SHA256SUMS` (exactly the six files above, by their uploaded names)

and three LocalFlow Preview files for Linux and Windows, with their own trust
file:

- `LocalFlow-Preview-0.2.6-linux-x86_64.tar.gz`
- `LocalFlow-Preview-0.2.6-windows-x86_64.zip`
- `SHA256SUMS-gpui-preview` (exactly those two)

There is no macOS Preview archive any more: on macOS the GPUI app is the
default app above, and `scripts/install_gpui_preview.sh` there only removes an
old `LocalFlow Preview.app` (`--uninstall`).

Every check fails closed, before anything is uploaded:

- `scripts/mac_app_assets.sh` stages exactly the two macOS app archives. It
  refuses a tag that doesn't match `rust/lf-desktop/Cargo.toml`'s version,
  artifacts that aren't exactly one directory per architecture, and an archive
  that is missing, extra, misnamed, doesn't match its build leg's `.sha256` or
  doesn't hold the single root `LocalFlow.app`.
- `shasum -a 256 -c SHA256SUMS` must pass, every staged asset must be listed
  under its exact (space-free) upload name, and `SHA256SUMS` must have exactly
  six lines.
- `scripts/gpui_preview_assets.sh` refuses to stage the previews if the tag
  doesn't match the desktop version, if the downloaded artifacts aren't exactly
  one per platform (Linux, Windows), or if an archive is missing, extra,
  misnamed, doesn't match its build checksum or doesn't hold its platform's
  layout.

The source archives are reproducible and the tag version must match
`pyproject.toml`. No tag or release is published just by pushing a branch.
Before announcing the release, confirm that the published
`raw.githubusercontent.com/CortexRND/localflow/v0.2.6/install.sh` and
`install.ps1` hash to the README digests.

**Dry run first.** Start **Mac installer** with `workflow_dispatch` on the
release branch before tagging. It builds and validates the DMG and runs every
`gpui-package.yml` leg, including the macOS `install.sh` smoke test, but the
`release` job runs only for a tag push (`github.event_name == 'push'`), so a
manual run, on a branch or on a tag, uploads nothing. A tag run never
rewrites a release that is already published: it stops when the existing
release is not a draft. The `release` job, the
draft-then-publish sequence and the six-line `SHA256SUMS` are covered only by
fixture tests until the first tag runs them for real.

The macOS app is ad-hoc signed only (no Developer ID or notarization); say so
in the release notes. `install.sh` downloads it with `curl`, which doesn't add
a quarantine attribute.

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

### macOS app note for release notes

Add this too while the default macOS app changes from `lf-hub` to
`lf-desktop` (adjust the version):

> **macOS:** LocalFlow's Mac app is now the native GPUI app. The installer
> downloads it ready-built for your Mac (Apple silicon or Intel), checks it
> against this release's `SHA256SUMS`, and needs macOS 13 or later and no
> developer tools. It replaces the previous app at
> `~/Applications/LocalFlow.app` and keeps it in `~/.localflow/app-backup/`;
> `bash ~/.localflow/app/install.sh --rollback` switches back. macOS may ask
> again for Microphone, Accessibility and Input Monitoring because the app's
> signature changed; if the hotkey or paste still doesn't work, remove the old
> LocalFlow entry under System Settings > Privacy & Security and add it again.
> Screen-reader users: the new app has no accessibility support yet; install
> the previous app with `LOCALFLOW_UI=legacy bash install.sh` (it is built on
> your Mac and needs Command Line Tools, Rust and CMake, which the installer
> sets up).

The permission re-prompt is the expected behaviour of an ad-hoc signed app
whose signature changes; it has not been observed on a Mac with this release.

For a manual release, check out the tag in a clean checkout on a Mac. The
macOS app archives must come from that same commit: download the
`localflow-app-macos-arm64` and `localflow-app-macos-x86_64` artifacts of a
`workflow_dispatch` run of **Mac installer** on the release branch at the
tagged commit (a manual run never publishes, even on a tag) into
`dist/mac-app-artifacts/` (one directory per artifact, as
`gh run download <run-id> -p 'localflow-app-macos-*' -D dist/mac-app-artifacts`
writes them), or build each one with `bash scripts/build_gpui_package.sh
<absolute dir>` on an Apple silicon and an Intel Mac with full Xcode and lay
the archive and its `.sha256` out the same way. Do the same for the
`gpui-preview-*` artifacts in `dist/gpui-preview-artifacts/`. Then:

```sh
git checkout v0.2.6 &&
bash scripts/build_mac_installer.sh &&
bash scripts/release-assets.sh v0.2.6 &&
cp dist/LocalFlow-Installer.dmg dist/release/LocalFlow-Installer.dmg &&
cp "packaging/windows/Install LocalFlow.cmd" dist/release/Install.LocalFlow.cmd &&
(cd dist/release && shasum -a 256 LocalFlow-Installer.dmg Install.LocalFlow.cmd >> SHA256SUMS) &&
bash scripts/mac_app_assets.sh v0.2.6 dist/mac-app-artifacts dist/mac-app-release &&
cp dist/mac-app-release/* dist/release/ &&
(cd dist/release && shasum -a 256 LocalFlow-0.2.6-macos-arm64.tar.gz LocalFlow-0.2.6-macos-x86_64.tar.gz >> SHA256SUMS) &&
(cd dist/release && shasum -a 256 -c SHA256SUMS) &&
bash scripts/gpui_preview_assets.sh v0.2.6 dist/gpui-preview-artifacts dist/gpui-preview-release &&
cp dist/gpui-preview-release/* dist/release/ &&
gh release create v0.2.6 --verify-tag --generate-notes --draft &&
gh release upload v0.2.6 dist/release/* &&
gh release edit v0.2.6 --draft=false
```
