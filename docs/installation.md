# Installation, upgrades, permissions, and autostart

This guide carries the detailed install behavior that the README summarizes. Use the current release-pinned, checksum-verified one-line commands in [README.md](../README.md#macos-and-linux) for macOS/Linux or [README.md](../README.md#windows) for Windows; they are the canonical copies updated for every release.

## Easiest install (no Terminal needed)

**macOS:** download `LocalFlow-Installer.dmg` from the
[latest release](https://github.com/CortexRND/localflow/releases/latest) (or from
the artifacts of a "Mac installer" run on the Actions tab).

The DMG is unsigned and not notarized. On macOS 15 and later (including macOS
26), opening the downloaded DMG may show a dialog saying it "is damaged and
can't be opened", with only **Cancel** and **Move to Trash**. There is no
**Open Anyway** for this dialog, and Privacy & Security does not fix it. Click
**Cancel**, not **Move to Trash**, then either:

- use the verified one-line Terminal install under
  [macOS and Linux](../README.md#macos-and-linux) (recommended; it does not need the DMG), or
- remove the download quarantine from the DMG you got from the official
  release:

  ```sh
  xattr -d com.apple.quarantine ~/Downloads/LocalFlow-Installer.dmg
  ```

  Then open the DMG again and double-click **Install LocalFlow**. A window
  installs everything, which takes several minutes, and LocalFlow opens when it
  is done.

Whichever installation method you use (Terminal or DMG), macOS installs the
native **LocalFlow.app** (the GPUI app, `lf-desktop`) by default since v0.2.6.
The installer downloads the prebuilt app for your Mac (Apple silicon or Intel)
from the same release and checks its SHA-256 against the release's
`SHA256SUMS` before replacing anything. It needs **macOS 13 or later** (higher
if a bundled library needs it; the installer checks before replacing anything) and no
developer tools: no Command Line Tools, Rust, CMake, Python or virtual
environment. The app is ad-hoc signed, not notarized, so the checksum proves the
download matches the release, not who published it.

macOS may ask again for **Microphone**, **Accessibility** and **Input
Monitoring** after the install (and after each upgrade), because the app's
signature changed (expected for an ad-hoc signed app; not yet observed with
this release). If the hotkey or paste still fails after you allowed them,
open System Settings > Privacy & Security, remove the old LocalFlow entry from
the list in question and add LocalFlow again.

The previous app (for example the v0.2.5 app) and its login agent are kept in
`~/.localflow/app-backup`. To go back to it, run:

```sh
bash ~/.localflow/app/install.sh --rollback
```

Running `--rollback` again swaps back; it works offline. A LocalFlow Preview
app installed earlier (`~/Applications/LocalFlow Preview.app`) is moved into the
same backup folder, since LocalFlow.app replaces it.

The GPUI app has no screen-reader support yet. For VoiceOver, or on macOS older
than 13, install the previous AppKit app (`lf-hub`), built on your Mac:

```sh
LOCALFLOW_UI=legacy bash install.sh
```

That build needs Apple's Command Line Tools (accept the installation dialog if
prompted), installs Rust automatically, and installs missing CMake with
Homebrew; without Homebrew, install CMake first (https://cmake.org/download/).

Linux and Windows continue to use Python. To choose the Python app on macOS:

```sh
LOCALFLOW_RUNTIME=python bash install.sh
```

The Python fallback provisions Python with uv when needed. All apps share
settings, history and notes. Speech models are downloaded by the selected app's
setup wizard on first launch, not redundantly by the installer. By default
the installer also installs and starts Ollama (with Homebrew on macOS) and
pulls the small `qwen2.5:1.5b` cleanup model (`--ollama-model <tag>` picks
another). That step never fails the install: offline, without Homebrew or
without permission it prints a warning and continues. Skip it with
`--no-ollama` (or `LOCALFLOW_NO_OLLAMA=1`).

The installer puts **LocalFlow** in `~/Applications` (Applications → LocalFlow)
and starts it at login (a login agent runs it in the background). The first
time you open it, it shows the setup window; after setup it keeps dictation and
the menu bar running even when you close the window. Opening it again (Dock,
Finder or Applications) brings the window back; quit it from the menu bar item
or with Cmd+Q. To remove the app, its login agent and the backup (your
settings, history and models stay):

```sh
bash ~/.localflow/app/install.sh --uninstall
```

Once the DMG's quarantine is removed as above, **Install LocalFlow** opens
without a further warning (seen on macOS 26). If macOS still blocks it the first
time you open it, close the warning, go to System Settings > Privacy & Security,
scroll down to Security, click **Open Anyway** next to the message about the
app, and confirm with **Open Anyway** and your password or Touch ID. (On macOS
15 and later, right-click > **Open** no longer offers this bypass.) The DMG's
`Read Me.txt` gives the same steps. LocalFlow.app itself is downloaded by the
installer, not by your browser, so it does not carry the quarantine flag and
opens without this step.

**Windows:** download `Install LocalFlow.cmd` from the same release (or the
Actions artifact) and double-click it.

## Platform support

| Platform | Dictation, paste, autostart, notifications | Meetings |
| --- | --- | --- |
| macOS | Full support | Supported |
| Linux | Best-effort support | Disabled |
| Windows | Best-effort support | Disabled |

## macOS and Linux

Use the verified one-line install commands in [README.md](../README.md#macos-and-linux). They download the installer for the pinned release, check its SHA-256, then run it. The `--no-ollama` variant uses the same verification and skips the optional Ollama setup.

(The check uses `sha256sum -c -` when available and falls back to `shasum -a 256 -c -`, so it works on Linux and macOS.) It also installs and starts Ollama and pulls the small `qwen2.5:1.5b` cleanup model for local transcript cleanup unless you use the `--no-ollama` command.

The installer is pinned to release `v0.2.7`. Whether or not git is installed,
it downloads `localflow-0.2.7.tar.gz` from that release and verifies it against
the release's `SHA256SUMS` before unpacking; it stops and deletes the download
if the checksum file or hash is missing or does not match. On macOS it then
downloads `LocalFlow-0.2.7-macos-arm64.tar.gz` or
`LocalFlow-0.2.7-macos-x86_64.tar.gz` (the app, matching your Mac; Apple
silicon gets arm64 even from a Rosetta Terminal), checks it against the same
`SHA256SUMS`, checks every file in the archive and the app itself (identity,
version, signature, minimum macOS, and that it starts), and only then replaces
`~/Applications/LocalFlow.app`. If anything fails, including a missing download
when offline, your current app and login agent stay as they were. An existing install
in `~/.localflow/app` (including an older git checkout made by a previous
installer) is replaced by the verified archive only after verification
succeeds, keeping its `.venv`; a destination that is not a LocalFlow install is
never overwritten. A replaced git checkout is never deleted, even a clean one:
it is moved as is (uncommitted, staged and untracked files, unpushed commits,
stashes and all git metadata) to a sibling backup such as
`~/.localflow/app.git-backup-20261120-101500-4242`, and the installer prints
the exact path. Delete the backup yourself once you have recovered anything
you need from it. A linked git worktree or submodule (whose `.git` is a file)
is never replaced: moving it would break its repository's bookkeeping, so the
installer stops with an explanation and changes nothing. The installer does not pin a git commit: the release tag
points at the merge commit that contains `install.sh`, and a file cannot embed
the hash of a commit that includes it.

Or run from a checkout:

```sh
git clone https://github.com/CortexRND/localflow.git
cd localflow
./install.sh
```

On macOS a checkout (or a `LOCALFLOW_REF` install) never downloads the
release's app: it builds LocalFlow.app from that source, which needs full Xcode
(the GPUI app compiles Metal shaders; the Command Line Tools alone are not
enough), Rust and CMake. Without them the installer stops and names the
alternatives: `LOCALFLOW_UI=legacy`, or `LOCALFLOW_APP_ARCHIVE=/absolute/path/LocalFlow-<ver>-macos-<arch>.tar.gz`
with its `.sha256` file beside it, which installs an app archive you built
(checked against that file, not against a release).

On Linux, and on macOS with `LOCALFLOW_RUNTIME=python`, the installer creates
a Python environment and installs LocalFlow. On macOS, Homebrew, git and a supported Python are optional
(the installer falls back to a uv-managed Python 3.12, and default installs use
the release archive rather than git); its setup app is placed in
`~/Applications`. Linux installs
system dependencies and creates `~/.local/bin/lf` plus desktop launchers. When
run outside a checkout, the app is installed to `~/.localflow/app`; override
it with `LOCALFLOW_HOME`.

`LOCALFLOW_REF` overrides the pinned release with any branch, tag or commit
(for example `LOCALFLOW_REF=main bash install.sh`). When git is usable, a
branch (`main`, `refs/heads/main` or `origin/main`), tag or full commit SHA
works: a fresh install clones `LOCALFLOW_REPO_URL` (default: this repository),
and every install, fresh or existing, then fetches the ref from origin and
checks out the fetched commit detached, so a rerun always picks up the latest
commit of a branch rather than a stale local copy (`origin/main` and
`refs/remotes/origin/main` are fetched as origin's branch `main`). An existing archive
install is switched to git too: the clone, fetch and checkout happen in a
temporary directory next to it, and the archive install (and its `.venv`, which
is kept) is replaced only once they succeed. If any git step fails the existing
install is left as is and the installer stops; it does not fall back to an
archive. Only without a usable git does the installer download GitHub's
archive for the ref, with a warning (such archives cannot resolve names like
`origin/main`). This is an unverified
override: the source for a custom ref is not checksum-verified, and the
installer prints a warning saying so.

## Windows

Use the verified one-line install command in [README.md](../README.md#windows). It downloads the installer for the pinned release, checks its SHA-256, then runs it.

To install and start Ollama for optional transcript cleanup, add
`-WithOllama` to the `powershell` command inside the success branch.

Without git, the installer downloads `localflow-0.2.7.zip` from the `v0.2.7`
release and verifies it against the release's `SHA256SUMS`
(`Get-FileHash -Algorithm SHA256`); with git it checks out the `v0.2.7` tag.
As on macOS and Linux, `LOCALFLOW_REF` is an unverified override.

Or run from a checkout:

```powershell
git clone https://github.com/CortexRND/localflow.git
cd localflow
.\install.ps1
```

The installer creates a Python environment, Start Menu shortcuts, and the
`lf` command in `.venv\Scripts`. Run outside a checkout, it installs to
`$HOME\.localflow\app` by default; override it with `LOCALFLOW_HOME`.

After installation, reopen setup to switch models at any time:

```bash
lf setup
```

For terminal-only or automated setup, use `lf setup --cli` or
`lf setup --cli --yes --stt fw-base --llm none`. `lf models list` shows model
download status, and `lf doctor` checks local prerequisites.

## macOS permissions

Grant on first run:
1. **Microphone**: System Settings → Privacy & Security → Microphone → Terminal (or your app launcher)
2. **Accessibility**: System Settings → Privacy & Security → Accessibility → Terminal (for paste injection)

## Run on login (always on)

Install a launchd LaunchAgent so localflow starts automatically:

```bash
lf agent install
lf agent status      # running / loaded, not running / not loaded
lf agent uninstall
```

Once installed, localflow runs on every login and relaunches if it crashes;
a clean exit stays down until next login (`KeepAlive` = `SuccessfulExit:
false`) — so a manually-started instance holding the single-instance lock
can exit 0 without triggering a relaunch loop.

Grant **Microphone** and **Accessibility** permissions to the `.venv` Python
binary (the interpreter the LaunchAgent actually runs), not just Terminal —
System Settings → Privacy & Security → Microphone / Accessibility → add
`.venv/bin/python3` (or use the `+` button and navigate to it).
