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
  installs everything, and LocalFlow opens when it is done.

Whichever installation method you use (Terminal or DMG), macOS installs the
native **LocalFlow.app** (the GPUI app, `lf-desktop`, bundled with `lf` and
`localflow-mcp`). The installer downloads the prebuilt app for your Mac
(Apple silicon or Intel) from the same release and checks its SHA-256 against
the release's `SHA256SUMS` before replacing anything. It needs **macOS 13 or
later** (higher if a bundled library needs it; the installer checks before
replacing anything) and no developer tools: no Command Line Tools, Rust, CMake,
or Python. The app is ad-hoc signed, not notarized, so the checksum proves the
download matches the release, not who published it.

macOS may ask again for **Microphone**, **Accessibility**, and **Input
Monitoring** after the install (and after each upgrade), because the app's
signature changed (expected for an ad-hoc signed app). If the hotkey or paste
still fails after you allowed them, open System Settings > Privacy & Security,
remove the old LocalFlow entry from the list in question, and add LocalFlow
again.

The previous app and its login agent are kept in `~/.localflow/app-backup`. To
go back to it, run:

```sh
bash ~/.localflow/app/install.sh --rollback
```

Running `--rollback` again swaps back; it works offline. A LocalFlow Preview
app installed earlier (`~/Applications/LocalFlow Preview.app`) is moved into the
same backup folder, since `LocalFlow.app` replaces it.

The legacy Python runtime and AppKit app have been retired. Passing
`LOCALFLOW_RUNTIME=python` or `LOCALFLOW_UI=legacy` stops the installer with
exit status 2 before anything is changed. All existing settings, history, and
notes in `~/.localflow` remain compatible.

Speech models are downloaded by the app's setup wizard on first launch, not
redundantly by the installer. By default the installer also installs and starts
Ollama (with Homebrew on macOS) and pulls the small `qwen2.5:1.5b` cleanup model
(`--ollama-model <tag>` picks another). That step never fails the install:
offline, without Homebrew, or without permission it prints a warning and
continues. Skip it with `--no-ollama` (or `LOCALFLOW_NO_OLLAMA=1`).

The installer puts **LocalFlow** in `~/Applications` (Applications → LocalFlow)
and starts it at login (a login agent runs `lf-desktop --background`). The first
time you open it, it shows the setup window; after setup it keeps dictation and
the menu bar running even when you close the window. Opening it again (Dock,
Finder, or Applications) brings the window back; quit it from the menu bar item
or with Cmd+Q. To remove the app, its login agent, and the backup (your
settings, history, and models stay):

```sh
bash ~/.localflow/app/install.sh --uninstall
```

Once the DMG's quarantine is removed as above, **Install LocalFlow** opens
without a further warning. If macOS still blocks it the first time you open it,
close the warning, go to System Settings > Privacy & Security, scroll down to
Security, click **Open Anyway** next to the message about the app, and confirm
with **Open Anyway** and your password or Touch ID. (On macOS 15 and later,
right-click > **Open** no longer offers this bypass.) The DMG's `Read Me.txt`
gives the same steps. `LocalFlow.app` itself is downloaded by the installer, not
by your browser, so it does not carry the quarantine flag and opens without this
step.

**Windows:** download `Install LocalFlow.cmd` from the same release (or the
Actions artifact) and double-click it.

## Platform support

| Platform | Dictation, paste, autostart, notifications | Meetings |
| --- | --- | --- |
| macOS | Full support (`LocalFlow.app`) | Supported |
| Linux | Best-effort support (X11 global shortcuts; Wayland paste via `wtype`) | Disabled |
| Windows | Best-effort support (`lf-desktop.exe`) | Disabled |

## macOS and Linux

Use the verified one-line install commands in [README.md](../README.md#macos-and-linux).
They download the installer for the pinned release, check its SHA-256, then run
it. The `--no-ollama` variant uses the same verification and skips the optional
Ollama setup.

(The check uses `sha256sum -c -` when available and falls back to
`shasum -a 256 -c -`, so it works on Linux and macOS.)

The installer is pinned to release `v0.2.7`. Whether or not git is installed,
it downloads `localflow-0.2.7.tar.gz` from that release and verifies it against
the release's `SHA256SUMS` before unpacking into `~/.localflow/app` (override
with `LOCALFLOW_HOME`); it stops and deletes the download if the checksum file
or hash is missing or does not match.

- **macOS:** downloads `LocalFlow-0.2.7-macos-arm64.tar.gz` or
  `LocalFlow-0.2.7-macos-x86_64.tar.gz` (matching your Mac; Apple silicon gets
  `arm64` even from a Rosetta Terminal), checks it against `SHA256SUMS`, checks
  every file in the archive and the app itself (identity, version, signature,
  minimum macOS, and that `lf-desktop --version` runs), and only then replaces
  `~/Applications/LocalFlow.app` (which also bundles `lf` and `localflow-mcp`
  in `Contents/MacOS/`).
- **Linux (`x86_64`):** downloads `LocalFlow-Preview-0.2.7-linux-x86_64.tar.gz`,
  checks it against `SHA256SUMS-gpui-preview`, verifies `MANIFEST.json` and
  `lf-desktop --version`, installs into `~/.local/share/localflow-preview`,
  symlinks `lf-desktop`, `lf`, `localflow-mcp`, and `localflow-preview` into
  `~/.local/bin/`, and writes `~/.local/share/applications/localflow.desktop`.
  Previous installs are backed up to `~/.localflow/linux-backup` so `--rollback`
  and `--uninstall` work on Linux too. Note: on Linux (and Windows), `lf-desktop`
  opens as a front end by default; launch with `--engine` and click **Start here**
  for local dictation.

If anything fails, including a missing download when offline, your current app
and login agent stay as they were. A destination that is not a LocalFlow install
is never overwritten. A replaced git checkout in `~/.localflow/app` is never
deleted: it is moved intact to a sibling backup such as
`~/.localflow/app.git-backup-20261120-101500-4242` and the installer prints the
exact path. A linked git worktree or submodule (whose `.git` is a file) is never
replaced.

Or run from a checkout:

```sh
git clone https://github.com/CortexRND/localflow.git
cd localflow
./install.sh
```

From a checkout (or with `LOCALFLOW_REF`), the installer builds the package from
that source via `scripts/build_gpui_package.sh`:

- On **macOS**, building `lf-desktop` requires full Xcode (`xcrun metal` for
  GPUI Metal shaders; Command Line Tools alone are not enough), Rust, and CMake.
  Without Xcode, pass a prebuilt archive instead:
  `LOCALFLOW_APP_ARCHIVE=/absolute/path/LocalFlow-<ver>-macos-<arch>.tar.gz`
  with its `.sha256` file beside it.
- On **Linux**, building from source requires Rust, CMake, clang/libclang, and
  the GPUI/audio system libraries listed in
  [rust/lf-desktop/README.md](../rust/lf-desktop/README.md#platform-support-and-prerequisites),
  or pass `LOCALFLOW_APP_ARCHIVE=/absolute/path/LocalFlow-Preview-<ver>-linux-x86_64.tar.gz`
  with its `.sha256` sidecar.

`LOCALFLOW_REF` overrides the pinned release with any branch, tag, or commit
(for example `LOCALFLOW_REF=main bash install.sh`). This is an unverified
override and prints a warning saying so.

## Windows

Use the verified one-line install command in [README.md](../README.md#windows).
It downloads `install.ps1` for the pinned release, checks its SHA-256, then runs
it.

By default `install.ps1`:

1. Downloads `LocalFlow-Preview-0.2.7-windows-x86_64.zip` and
   `SHA256SUMS-gpui-preview` from the pinned `v0.2.7` release (override with
   `-Archive <path>` and `-Sha256 <path|digest>`, or `LOCALFLOW_RELEASE_BASE_URL`
   for testing).
2. Verifies the zip SHA-256 and extracts safely into a staging directory,
   verifying every file listed in `MANIFEST.json`.
3. Installs into `%LOCALAPPDATA%\Programs\LocalFlow` (override with
   `LOCALFLOW_HOME`), including `lf-desktop.exe`, `lf.exe`, `localflow-mcp.exe`,
   and the bundled Sherpa-ONNX / ONNX Runtime DLLs.
4. Adds the install directory to your user `PATH` and creates the
   **LocalFlow** Start Menu shortcut.

Useful `install.ps1` flags:

- `-NoLaunch`: install without launching `lf-desktop.exe`
- `-NoOllama` / `-WithOllama`: skip or enable optional Ollama installation
- `-Archive <path> -Sha256 <path|digest>`: install an offline or CI-built zip
- `-Uninstall`: remove the installed files, Start Menu shortcut, and user `PATH`
  entry (keeps `~/.localflow` settings, history, and models)

After installation, inspect status or reopen setup from any terminal:

```bash
lf status
lf hub --page setup
```

## macOS permissions

Grant on first run (and re-grant after upgrading an ad-hoc signed bundle if
macOS prompts):

1. **Microphone**: System Settings → Privacy & Security → Microphone → **LocalFlow**
2. **Accessibility**: System Settings → Privacy & Security → Accessibility → **LocalFlow** (for paste injection)
3. **Input Monitoring**: System Settings → Privacy & Security → Input Monitoring → **LocalFlow** (for global shortcuts)

## Run on login (always on)

On macOS, `install.sh` configures the `com.cortexrnd.localflow` LaunchAgent to
run `~/Applications/LocalFlow.app/Contents/MacOS/lf-desktop --background` on
login. You can toggle **Launch at login** from the app's Settings → General page
or inspect/manage it with:

```bash
lf agent status
lf agent install
lf agent uninstall
```

Once installed, LocalFlow starts automatically on login and relaunches if it
crashes; a clean exit stays down until next login (`KeepAlive` =
`SuccessfulExit: false`).
