# lf-desktop: LocalFlow's native desktop app (GPUI)

A native desktop window for LocalFlow, drawn with [GPUI](https://crates.io/crates/gpui)
(pinned `=0.2.2`). It reads and writes the stores LocalFlow already uses (config TOML,
history SQLite, `dictionary.json`, `hot_phrases.json`, keyring) and talks to the
existing local HTTP service for Ask, Meetings and Prompts.

**This is LocalFlow's desktop app on macOS, Linux, and Windows.** The legacy
Python runtime and AppKit `lf-hub` app have been retired.

- On **macOS**, `install.sh` installs `lf-desktop` (bundled with `lf` and
  `localflow-mcp`) as `~/Applications/LocalFlow.app`
  (`com.cortexrnd.localflow.app`) from a prebuilt, checksum-verified release
  archive ([Packages](#packages-and-default-installers)). That app owns
  dictation: it runs the Rust runtime itself, starts it once LocalFlow is set
  up, keeps running in the menu bar when its window is closed, and manages
  start at login ([Default macOS app](#default-macos-app-owner-mode)).
- On **Linux**, `install.sh` installs the prebuilt archive (bundling
  `lf-desktop`, `lf`, and `localflow-mcp`) into
  `~/.local/share/localflow-preview`, links the binaries into `~/.local/bin/`,
  and writes `~/.local/share/applications/localflow.desktop`.
- On **Windows**, `install.ps1` installs the prebuilt zip (bundling
  `lf-desktop.exe`, `lf.exe`, and `localflow-mcp.exe`) into
  `%LOCALAPPDATA%\Programs\LocalFlow`, adds it to user `PATH`, and creates the
  Start Menu shortcut.

Outside the default macOS app, `lf-desktop` runs dictation when started with
`--engine` and **Start here** on Home. See [Known limitations](#known-limitations)
for what has and has not been interactively verified on each platform.

## Migration history

The migration from the legacy Python/Tk and AppKit front ends to pure Rust +
GPUI (`lf-desktop`) completed across five milestones: parallel front end,
runtime/global-input parity, cross-platform packaging, default-installer
promotion, and retirement of the Python package and `lf-hub`.

## Build and run

```bash
cargo build --manifest-path rust/lf-desktop/Cargo.toml          # -> rust/lf-desktop/target/debug/lf-desktop
scripts/run_gpui.sh --sandbox                                     # build + run with example data
scripts/run_gpui.sh --page history                                # build + run on your real data
LF_DESKTOP_RELEASE=1 scripts/run_gpui.sh                          # optimised build

cargo test   --manifest-path rust/lf-desktop/Cargo.toml --workspace
cargo fmt    --manifest-path rust/lf-desktop/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/lf-desktop/Cargo.toml --workspace --all-targets -- -D warnings

# Runtime-enabled build: native speech engine (whisper.cpp / Parakeet ONNX),
# model inspection/download/delete, the setup trial and the opt-in engine.
cargo build  --manifest-path rust/lf-desktop/Cargo.toml --features runtime
cargo test   --manifest-path rust/lf-desktop/Cargo.toml --workspace --features runtime
rust/lf-desktop/target/debug/lf-desktop --engine     # then press "Start here" on Home
```

`lf-desktop --help` lists the options:

| Option | Effect |
|---|---|
| `--page <PAGE>` | `home`, `history`, `dictionary`, `snippets` (also `"Hot Phrases"`), `style`, `ask`, `meetings`, `prompts`, `models`, `settings`, `setup`. An unknown page opens Home with a notice |
| `--setup` | Opens the setup wizard (or hands it to the window already open) |
| `--engine` | Lets this window run dictation (Home → **Start here**). Needs a `--features runtime` build; refused with the rebuild command otherwise, and always refused with `--sandbox`. Nothing starts until you press Start. The default macOS app doesn't need it ([owner mode](#default-macos-app-owner-mode)) |
| `--background` | Starts without showing or activating the window; it appears when LocalFlow is opened again (Dock, Finder, `open`, a hand-off or the menu bar's Open). The default macOS app's login agent passes it. The hidden start is macOS-only: gpui 0.2.2's Linux backends ignore `WindowOptions.show`, so on other platforms the window is shown (the flag is otherwise unchanged). If a window is already running it exits 0 and changes nothing. Not with `--sandbox*`, `--agents-launcher` or `--handoff` |
| `--handoff` | Only hands the request (`--page`, `--setup`) to an already open window and exits 0; when none is open it starts nothing and exits **3**. `lf` uses it to reach a running default macOS app before starting one. Not with `--sandbox*`, `--agents-launcher` or `--background` |
| `--sandbox` | Uses isolated example data and in-process fake services (also `LOCALFLOW_SANDBOX=1`) |
| `--data-dir <DIR>` | Sandbox directory, only valid with `--sandbox` |
| `--sandbox-reset` | Re-seeds the sandbox directory (refused while that sandbox is open in another window) |
| `--sandbox-exercise` | Writes once to each sandbox store (Settings, a provider key, Hot Phrases, History, Prompts) through the page controllers, prints one line per store and exits without a window. Only valid with `--sandbox`; refused while that sandbox is open in another window; used by Gate 2 |

An unknown argument, a flag combination listed above as not allowed, or
`--engine` where it can't run, exits with status 2. A first
launch with no setup marker in the config (and no `--page`) opens the wizard,
using the Hub's `hub_route::plan_initial_route` policy.

### System tray

On Linux and Windows, LocalFlow shows a tray item while the desktop window is
running; on macOS it is a menu bar item. Right-click it (on macOS, click it or
reach it with the keyboard) for runtime status, **Open LocalFlow**, the dictation
switch and **Quit LocalFlow**. The switch uses the active config (the isolated
config in sandbox mode). **Paste last transcript** is enabled only while this
window's dictation engine is running; it never sends commands to another
runtime. Closing the last window quits the app, except in the default macOS
app, which hides instead and keeps the menu bar item and dictation running
until **Quit LocalFlow** (or Cmd+Q).

On Linux the tray uses the session D-Bus and needs a StatusNotifierItem host,
such as KDE Plasma or GNOME with an AppIndicator extension. If the host is
unavailable, the window still runs.

On macOS the menu bar item uses a template icon (tinted for light and dark menu
bars) and is not shown in `--sandbox`, so sandbox automation leaves the menu bar
alone. **Paste last transcript** checks the target once, when the window
handles the request: if the app that was frontmost when you chose it is
LocalFlow, unknown, or no longer frontmost, nothing is pasted, no app is
activated and the clipboard is untouched; a toast in the LocalFlow window asks
you to switch to the target app and choose it again. Choosing it again before
LocalFlow has handled the first request does nothing. After the check passes,
the paste goes through the engine queue and a history lookup (which waits if
the history database is busy) before the paste keystroke, and goes to whichever
app is frontmost then, as with the paste shortcut. The item is not interactively
verified on macOS yet (UI QA waived); an earlier native probe exercised the
status item and its menu callbacks.

The crate is a **standalone Cargo workspace** with its own `Cargo.lock`, so GPUI's
dependency tree and system libraries stay out of the `rust/` workspace and its CI.
`.github/workflows/gpui.yml` is an additive workflow that only runs when this crate
or one of its path dependencies changes:

- **Linux:** fmt, then clippy, the headless tests (including the shim's) and the
  build, each for the default build and for `--features runtime`.
- **macOS:** the shim tests and a full type-check of both builds, including the
  menu bar item.
- **Windows:** a type-check of the desktop and its native tray.

The runtime feature adds `lf-stt` (whisper.cpp needs CMake and libclang) and
`lf-ui/runtime`; its tests use temp directories and fakes only (no audio, keyboard
hook, model download or keyring).

`vendor/xattr-shim` is a member of this workspace and contains no unsafe code. GPUI's
tar dependency requires `xattr 0.2`, whose last release reads `libc::ENOATTR`,
which the libc version LocalFlow's keyring backend needs no longer has. The shim
keeps the 0.2 package name and version and re-exports upstream **xattr 1.x**. The
reason and the removal condition are in `vendor/xattr-shim/src/lib.rs`.

## Platform support and prerequisites

| Platform | Status |
|---|---|
| Linux (X11, and Wayland through GPUI's Wayland backend) | Built, packaged, and unit-tested in CI (`ubuntu-22.04` / `ubuntu-latest`, Mesa llvmpipe). Installed by `install.sh` into `~/.local/share/localflow-preview` with `lf-desktop`, `lf`, and `localflow-mcp` linked into `~/.local/bin`. Known limits: on a remote X11 desktop with software rendering (TigerVNC) the window body can stay blank, under Cage 0.1.4 redraws appeared only after a resize, and under Weston 9.0.0 it panics on start |
| macOS | Installed as `~/Applications/LocalFlow.app` by `install.sh` ([owner mode](#default-macos-app-owner-mode)), arm64 and x86_64, macOS 13.0 or later, bundling `lf-desktop`, `lf`, and `localflow-mcp`. Built, verified, and smoke-tested with `install.sh` in `gpui-package.yml`; `gpui.yml` type-checks both builds on macOS. Building from source needs full Xcode (`xcrun metal`); Command Line Tools alone are not enough |
| Windows | Built, PE-checked, and launched in `--sandbox` on `windows-latest` by `gpui-package.yml`; installed by `install.ps1` into `%LOCALAPPDATA%\Programs\LocalFlow` with `lf-desktop.exe`, `lf.exe`, and `localflow-mcp.exe`. Includes the native tray and, with `--engine`, Windows global hotkeys |

Linux build packages (Debian/Ubuntu names): `build-essential cmake clang pkg-config
libasound2-dev libfontconfig1-dev libfreetype-dev libwayland-dev libxkbcommon-dev
libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev libxcb-shape0-dev
libxcb-xfixes0-dev libvulkan-dev libzstd-dev`.
To run it you need a Vulkan driver (Mesa works, llvmpipe included) and a graphical
session (`DISPLAY` or `WAYLAND_DISPLAY`). The toolchain used here is Rust 1.99.

**Fonts.** The UI uses the first installed family from: Figtree, Inter, Cantarell,
Ubuntu, Noto Sans, Liberation Sans, DejaVu Sans. Figtree isn't bundled yet. Mono
text (key names, config keys) uses JetBrains Mono when it's installed. **Icons** are
Lucide outline SVGs (ISC, `assets/icons/LICENSE-lucide.txt`), embedded in the
binary.

## Packages and default installers

`scripts/build_gpui_package.sh` builds a ready-to-run package of a release
`lf-desktop` **with** `--features runtime` alongside `lf` and `localflow-mcp`,
natively for the machine it runs on (Linux x86_64, macOS arm64, macOS x86_64 or
Windows x86_64 under Git Bash with MSVC; `CARGO_BUILD_TARGET` is refused).
On macOS it needs full Xcode, not only Command Line Tools: GPUI's build
compiles its Metal shaders with `xcrun -sdk macosx metal`. It builds in
`rust/lf-desktop/target` unless `CARGO_TARGET_DIR` is set, and writes to
`dist/gpui-preview/` or the absolute directory you pass:

| Asset | Contents |
|---|---|
| `LocalFlow-Preview-<ver>-linux-x86_64.tar.gz` | `localflow-preview/`: `bin/lf-desktop`, `bin/lf`, `bin/localflow-mcp`, `lib/` (Sherpa-ONNX C and C++ API and ONNX Runtime `.so` files), `share/applications/localflow-preview.desktop`, `share/icons/localflow-preview.png`, `README.txt`, `MANIFEST.json` (version, measured ABI requirements, SHA-256 of every file) |
| `LocalFlow-<ver>-macos-arm64.tar.gz`, `LocalFlow-<ver>-macos-x86_64.tar.gz` | The macOS app, `LocalFlow.app`: `Contents/MacOS/lf-desktop`, `Contents/MacOS/lf`, `Contents/MacOS/localflow-mcp`, `Contents/Frameworks/` (Sherpa-ONNX C API and ONNX Runtime dylibs), `Contents/Resources/LocalFlow.icns`, `Contents/Resources/macos_launchagent.sh` (mode 755, a byte-identical copy of `scripts/macos_launchagent.sh`), `Contents/Info.plist`, `Contents/_CodeSignature/CodeResources`. `Info.plist`: `CFBundleIdentifier` `com.cortexrnd.localflow.app`, `CFBundleName`/`CFBundleDisplayName` `LocalFlow`, `CFBundleExecutable` `lf-desktop`, `LocalFlowRuntime` `rust`, `LSUIElement` `NO`, the microphone, Accessibility and Input Monitoring usage strings, and the computed `LSMinimumSystemVersion`. There is no separate speech helper binary: the speech helper is `lf-desktop --speech-helper`. `install.sh` installs it ([Default macOS app](#default-macos-app-owner-mode)) |
| `LocalFlow-Preview-<ver>-windows-x86_64.zip` | `LocalFlow Preview\`: `lf-desktop.exe`, `lf.exe`, `localflow-mcp.exe` (static CRT, no Visual C++ Redistributable), the Sherpa-ONNX C/C++ API and ONNX Runtime DLLs next to them, `README.txt`, `MANIFEST.json`. Installed by `install.ps1` into `%LOCALAPPDATA%\Programs\LocalFlow` |

Each archive comes with `<asset>.sha256`. Nothing in the output directory is
replaced until `scripts/verify_gpui_package.sh` has extracted the archive into
a fresh directory and checked the extracted copy:

- **Every platform:** only regular files and directories under the one expected
  root; `lf-desktop --version` matches `rust/lf-desktop/Cargo.toml`; `--help`
  works, `--sandbox --engine` is refused, and the `--speech-helper` mode exits
  cleanly on stdin EOF and rejects extra arguments. These run with an empty
  environment and a throwaway `HOME`; nothing opens a window, a device, the
  keyring or the network.
- **Linux:** the binary's `RUNPATH` is exactly `$ORIGIN:$ORIGIN/../lib` (set at
  link time by `build.rs`, no `patchelf`), each bundled library's is `$ORIGIN`,
  every `DT_NEEDED` entry is bundled or on the system allowlist below, `ldd`
  resolves the bundled libraries inside the package and the rest from system
  library directories, the symbol-version floor below holds for the binary and
  every bundled library, the files match `MANIFEST.json`, and the desktop entry
  passes `desktop-file-validate` (from `desktop-file-utils`, needed to build).
- **macOS:** the same relocation as `lf-hub`'s bundle: all non-system dylibs
  in `Contents/Frameworks` with `@rpath` install names, build-machine search
  paths removed (only `@executable_path/../Frameworks` and `@loader_path`), no
  dependency outside `/usr/lib` and `/System/Library`, nested dylibs and then
  the bundle ad-hoc signed with identifier `com.cortexrnd.localflow.app`, and
  `codesign --verify --deep --strict` on the extracted copy. The bundle must
  carry `com.cortexrnd.localflow.app` and `LocalFlowRuntime=rust`, hold only
  the files listed above, and ship an executable
  `Contents/Resources/macos_launchagent.sh` (compared byte for byte with
  `scripts/macos_launchagent.sh` when run from a checkout). `--help` must
  also list `--background` and `--handoff`.
- **Windows:** one flat folder; `llvm-readobj --coff-imports` on the `.exe`
  and every DLL finds only bundled DLLs or DLLs in `System32` (and
  `api-ms-win-*` sets), never `VCRUNTIME*`/`MSVCP*`; the imports and files
  match `MANIFEST.json`. The CLI smoke checks run with only `System32` on
  `PATH`. Zips are written and read with `bsdtar` (`System32\tar.exe`).

`.github/workflows/gpui-package.yml` runs this on `ubuntu-22.04`,
`macos-latest` (arm64), `macos-15-intel` (x86_64) and `windows-latest`, and
re-verifies a copy outside the checkout. On Linux it runs the preview
installer below twice and then `--uninstall` in a temporary `HOME` (with
`--no-launch`) and uploads `gpui-preview-linux-x86_64`. On macOS it runs the
real `install.sh` with the archive it just built (`LOCALFLOW_APP_ARCHIVE`,
`LOCALFLOW_SKIP_LAUNCHCTL=1`, `--no-launch`) in a temporary `HOME` seeded
with an `lf-hub` bundle and login agent: upgrade, backup, `--rollback` both
ways, reinstall and `--uninstall`, checking `codesign`, the plist, the helper
and the agent's `ProgramArguments`; it uploads `localflow-app-macos-arm64` /
`localflow-app-macos-x86_64`. On Windows it uploads
`gpui-preview-windows-x86_64` and instead unzips
the archive with `Expand-Archive`, starts `lf-desktop.exe --sandbox` and
requires a window that stays up for 5 s (screenshot in the
`windows-launch-screenshot` artifact), then stops it. It runs on pull requests and pushes to `main` that touch the
package inputs, and on manual dispatch; `mac-installer.yml` calls it only for
release tags and manual runs, so a pull request builds the native legs once.
On release tags `mac-installer.yml` publishes them (see `docs/releasing.md`):
the two macOS app archives under the release's `SHA256SUMS` (the file
`install.sh` trusts), the Linux and Windows previews under
`SHA256SUMS-gpui-preview`. No macOS preview archive is built any more.

### Installing the preview (Linux)

`scripts/install_gpui_preview.sh` needs no Rust toolchain. It uses Bash, `tar`,
`sha256sum` or `shasum` and `curl` (downloads only).

```bash
scripts/install_gpui_preview.sh                    # the v0.2.6 package, checked against SHA256SUMS-gpui-preview
scripts/install_gpui_preview.sh --release vX.Y.Z   # a later release (v0.2.3 or newer)
scripts/install_gpui_preview.sh --archive LocalFlow-Preview-0.2.6-linux-x86_64.tar.gz \
    --sha256 LocalFlow-Preview-0.2.6-linux-x86_64.tar.gz.sha256 --no-launch   # CI artifact or offline copy
scripts/install_gpui_preview.sh --uninstall
```

The default download installs from the `v0.2.6` release; `v0.2.3` was the
first one that carried preview assets, and earlier releases have none. Without a release, use a
`gpui-preview-<platform>` artifact with `--archive` and `--sha256` (a
`.sha256` file, a `SHA256SUMS-gpui-preview` file or the digest itself).

**On macOS** the script no longer installs anything: the GPUI app is the
default app there, installed and updated by `install.sh`. Run on a Mac, it
refuses with a pointer to `install.sh` and changes nothing; only
`--uninstall` still works, and removes an old `~/Applications/LocalFlow Preview.app`
(bundle id `com.cortexrnd.localflow.desktop-preview`) that an earlier version
of the script installed, refusing anything else at that path. `install.sh`
also moves such a Preview into `~/.localflow/app-backup/` when it installs
the default app.

| Platform | Installed (and the only paths the script owns) |
|---|---|
| Linux | `~/.local/share/localflow-preview/`, the `~/.local/bin/localflow-preview` symlink and `~/.local/share/applications/localflow-preview.desktop` |
| macOS (`--uninstall` only) | `~/Applications/LocalFlow Preview.app` (bundle id `com.cortexrnd.localflow.desktop-preview`) |

- It refuses an archive whose checksum is missing or wrong, whose name is not
  for this platform, or that contains links, special files, paths outside its
  root or files that don't match its `MANIFEST.json` (Linux). On macOS it
  installs nothing (`--uninstall` only), so these checks are Linux's; the
  default macOS app is checked by `install.sh`. It also checks that `lf-desktop --version`
  runs from the unpacked copy, which proves the bundled and listed system
  libraries load on this machine.
- It refuses to replace or remove anything at its paths that it didn't install
  (identified by the bundle id, `MANIFEST.json` and a marker line in the
  desktop entry). It unpacks beside the destination, swaps it in by rename and
  restores the previous install if any step fails.
- It never touches `install.sh`'s files: `lf`, `localflow`, `LocalFlow.app`
  (`com.cortexrnd.localflow.app`), its login agent, `localflow.desktop` or
  `localflow-setup.desktop`. It adds no login item and downloads no model.
- After installing it opens the app **with no arguments** (`--no-launch`
  skips this; it only launches when a display is present). The window is a
  front end; to let it dictate, start it with `--engine` and press **Start
  here**: `localflow-preview --engine`.
- In real mode the preview uses the same config, `~/.localflow` data and
  keyring as the main LocalFlow app, exactly as step 2's `lf-desktop` does; its
  single-instance lock is its own (`~/.localflow/desktop/`). Uninstalling the
  preview leaves that data alone.

### Default macOS app (owner mode)

On macOS, `install.sh` installs this app as `~/Applications/LocalFlow.app`.
It downloads `LocalFlow-<ver>-macos-arm64.tar.gz` or `-x86_64.tar.gz` from the
release it is pinned to and checks it against that release's `SHA256SUMS`, so
no developer tools are needed. `LOCALFLOW_APP_ARCHIVE=<absolute path>` with the
archive's sibling `.sha256` installs a local build instead (reported as not
release-verified). The legacy Python runtime and AppKit app are retired:
setting `LOCALFLOW_RUNTIME` to anything other than `rust` or `LOCALFLOW_UI` to
anything other than `gpui` stops the installer with exit status 2 before
changing anything.

- **Upgrade and rollback.** The previous `LocalFlow.app` and its login-agent
  plist are kept in `~/.localflow/app-backup/` (with an old
  `LocalFlow Preview.app`, if the installer moved one there).
  `bash ~/.localflow/app/install.sh --rollback` swaps the backup back in; the
  app it replaces becomes the new backup, so a rollback can be undone the same
  way.
- **Who owns dictation.** The app is the *owner* when it runs as
  `lf-desktop` inside a `.app` that ships `Contents/Resources/macos_launchagent.sh`
  (`controllers::capabilities::owns_dictation`). Only `install.sh`'s bundle
  does; a `--features runtime` build is needed, and the sandbox never is one.
  A `cargo run` build, an old `LocalFlow Preview.app` and the Linux/Windows
  preview are not owners and behave as described elsewhere in this README.
- **Dictation starts by itself.** The owner has the engine without
  `--engine`. It starts it once at launch when LocalFlow is set up and the
  window isn't opening setup, and once after setup's **Apply and finish**.
  There is no automatic retry: if it can't start (for example before
  microphone permission is granted, or because another LocalFlow already
  dictates), Home says so and keeps **Start here**.
- **Closing hides.** The title bar's close button and Cmd+W hide the app;
  the window, menu bar item and engine keep running. **Quit LocalFlow** in
  the menu bar and Cmd+Q quit, asking first while the engine runs, as before.
  A Dock click, opening the app again from Finder, `open`, a hand-off from
  `lf` or the menu bar's **Open LocalFlow** shows the window again.
- **Start at login.** The login agent
  (`~/Library/LaunchAgents/com.cortexrnd.localflow.plist`) runs
  `…/LocalFlow.app/Contents/MacOS/lf-desktop --background`: dictation and the
  menu bar item start, the window stays hidden until the app is opened. The
  setup wizard's Review step shows **Start at login** On/Off and Apply installs
  or disables the agent; if that fails, setup stays saved and the wizard says
  "Setup saved, but start at login couldn't be changed: …". Settings →
  General → **Launch at login** is a switch over the same agent. Both use the
  bundled helper, not `lf agent`.
- **From `lf`.** `lf hub` opens this app directly (handing off to a running
  instance via `--handoff`, or starting it via `open -a` on macOS). See
  [Opening it from `lf`](#opening-it-from-lf).

### Opening it from `lf`

`lf hub` (`rust/lf/src/desktop_launch.rs`) opens `lf-desktop` directly on
macOS, Linux, and Windows:

```bash
lf hub
lf hub --page history
lf hub --page "Hot Phrases"
lf hub --page setup
```

- **Discovery:** checks `LOCALFLOW_DESKTOP_BIN` if set (must be an absolute
  path to an executable), otherwise checks the platform install location:
  - **macOS:** `~/Applications/LocalFlow.app/Contents/MacOS/lf-desktop`
    (`CFBundleExecutable=lf-desktop`, `com.cortexrnd.localflow.app`,
    `LocalFlowRuntime=rust`), then an older
    `~/Applications/LocalFlow Preview.app/Contents/MacOS/lf-desktop`.
  - **Linux:** `~/.local/share/localflow-preview/bin/lf-desktop` with
    `MANIFEST.json` `name = "localflow-preview"`.
  - **Windows:** `%LOCALAPPDATA%\Programs\LocalFlow\lf-desktop.exe` (or legacy
    `%LOCALAPPDATA%\Programs\LocalFlow Preview\lf-desktop.exe`) with
    `MANIFEST.json` `name = "localflow-preview"`.
- **Probe & launch:** verifies `--help` within 5 s before launching in a
  detached session (or using `--handoff` then `/usr/bin/open -a` on macOS).
  If no valid `lf-desktop` binary is found, `lf hub` exits 1 with installation
  instructions. With `LOCALFLOW_SANDBOX=1`, `lf hub` refuses to launch so a
  sandbox request never opens real data; run `lf-desktop --sandbox` directly.

### Linux runtime requirements

The verifier fails the build if the binary or any bundled library needs a
symbol version newer than glibc 2.35, `GLIBCXX_3.4.30` or `CXXABI_1.3.13`, so
the package needs a distribution at least as new as Ubuntu 22.04, Debian 12 or
Fedora 36. The measured requirement is recorded in `MANIFEST.json` (the first
build of this package on Ubuntu 22.04: `GLIBC_2.35`, `GLIBCXX_3.4.29`,
`CXXABI_1.3.9`).

System libraries the binary links directly (`DT_NEEDED`; the allowlist in
`scripts/verify_gpui_package.sh`). Sherpa-ONNX and ONNX Runtime are bundled.

| Library | Debian / Ubuntu | Fedora | Arch |
|---|---|---|---|
| `libc.so.6`, `libm.so.6`, `libdl.so.2`, `librt.so.1`, `libpthread.so.0`, `ld-linux-x86-64.so.2` | `libc6` | `glibc` | `glibc` |
| `libstdc++.so.6`, `libgcc_s.so.1` | `libstdc++6`, `libgcc-s1` | `libstdc++`, `libgcc` | `gcc-libs` |
| `libasound.so.2` | `libasound2` (`libasound2t64` on Ubuntu 24.04+) | `alsa-lib` | `alsa-lib` |
| `libxcb.so.1` | `libxcb1` | `libxcb` | `libxcb` |
| `libxkbcommon.so.0` | `libxkbcommon0` | `libxkbcommon` | `libxkbcommon` |
| `libxkbcommon-x11.so.0` | `libxkbcommon-x11-0` | `libxkbcommon-x11` | `libxkbcommon-x11` |

Loaded at run time and **not** proven by the package checks (a `DT_NEEDED`
closure says nothing about `dlopen` or GPU drivers): a Vulkan loader and
driver (`libvulkan1` + `mesa-vulkan-drivers`; `vulkan-loader` +
`mesa-vulkan-drivers`; `vulkan-icd-loader` + a `vulkan-*` driver), the Wayland
client library for Wayland sessions (`libwayland-client0`; `libwayland-client`;
`wayland`) and fontconfig/FreeType (`libfontconfig1`, `libfreetype6`;
`fontconfig`, `freetype`; `fontconfig`, `freetype2`), plus a graphical session.

### macOS notes

- **Signing:** ad-hoc only, with identifier `com.cortexrnd.localflow.app`. It
  is not Developer ID signed or notarized and has no Gatekeeper approval. The
  signature carries no publisher identity, and the release's `SHA256SUMS`
  comes from the same place as the archive, so `install.sh`'s check proves the
  archive is the released one, not who published it. The installer downloads
  with `curl`, which doesn't quarantine the app; an archive downloaded in a
  browser may be quarantined and need **Open Anyway** in System Settings >
  Privacy & Security.
- **Minimum macOS: 13.0 or later** (higher if a bundled library needs it).
  `lf-desktop` strongly links ScreenCaptureKit (GPUI's screen capture and
  `lf-meetings`' system audio). The framework first shipped in macOS 12.3, but
  `lf-meetings`' `ScreenCaptureKitSource` unconditionally configures
  `SCStreamConfiguration` audio capture (`capturesAudio`,
  `excludesCurrentProcessAudio`, `sampleRate`, `channelCount`), which Apple
  introduced in macOS 13.0. The builder therefore sets
  `MACOSX_DEPLOYMENT_TARGET=13.0` (a higher explicit value is kept; a lower
  one, including 12.3, is refused), and the verifier refuses an executable that
  records an older minimum. `LSMinimumSystemVersion` is the highest of the
  minimum OS recorded in the executable and each bundled dylib
  (`LC_BUILD_VERSION`) and the introduction version of each strongly linked
  framework in the verifier's table (ScreenCaptureKit 12.3, MetalFX 13.0); an
  image that strongly links such a framework while recording an older minimum
  fails. `LC_BUILD_VERSION` alone does not encode framework or API
  availability, and the table is not a complete SDK availability database. The
  minimum is not a list of macOS versions the app was tested on. macOS versions
  older than 13.0 are unsupported.
- **Permissions:** the default app has the main LocalFlow app's bundle id
  (`com.cortexrnd.localflow.app`), the same as `lf-hub`, and the same usage
  descriptions. Because every build is signed ad hoc, its signature changes at
  the switch from `lf-hub` and at every upgrade, so macOS is expected to ask
  again for Microphone, Accessibility and Input Monitoring; if the hotkey or
  paste still fails, remove the old LocalFlow entry in Privacy & Security and
  add it again. This is expected, not observed: permission prompts of the
  promoted app were not checked on a Mac, nor which process macOS attributes
  the request to when the app is started by launchd, Finder or `open`. An old
  `LocalFlow Preview.app` was its own TCC identity
  (`com.cortexrnd.localflow.desktop-preview`).
- **Speech helper:** as with `lf-hub`, the engine runs the speech model in a
  child process of the same signed executable (`lf-desktop --speech-helper`,
  an internal mode that takes no other argument and is refused in the sandbox).
  Linux runs the model in-process.

## Real mode vs sandbox

**Real mode** (the default) resolves LocalFlow's own locations through `lf_core`:

- `LOCALFLOW_CONFIG`, or `$XDG_CONFIG_HOME/localflow/config.toml`
- `~/.localflow/` for history, dictionary and hot phrases
- the API token for the local service
- the OS keyring for provider keys

Every config write reloads the latest file, validates the change with
`apply_config_update` and saves it atomically, all under `lf_ui::config_write`. So
fields you didn't touch, and changes another LocalFlow process made in the
meantime, are kept. The running LocalFlow runtime reads the same file.

**Sandbox** (`--sandbox`) works like this:

- It uses `--data-dir`, or by default `$XDG_DATA_HOME/localflow-desktop-sandbox`.
  That directory is never `~/.localflow` and never your config directory.
- On the first run it's seeded with clearly labelled example history, words,
  snippets and meeting notes. It's marked with `LOCALFLOW-DESKTOP-SANDBOX.txt`.
- It's **kept between launches**, so edits can be checked after a relaunch.
- `--sandbox-reset` re-seeds it, and refuses to delete a directory that has no
  marker. A non-empty directory that isn't a sandbox is refused too.
- History **Retry** is a labelled simulation: the failed example has a synthetic
  clip, and Retry runs the real text pipeline over the sandbox dictionary and
  snippets with a fixed transcript ("Sandbox: simulated result. No speech model
  ran."). No model, cleanup provider or key is used. Sandboxes seeded before
  this existed have no clip on that row; run `--sandbox-reset` to re-seed.
- Keys live in memory only. The OS keyring is never read or written.
- Ask, Meetings and Prompts use the existing in-process fakes, and no socket is
  opened. Ask runs its tool loop with fake LocalFlow tools over the example
  history and prompt queue and a scripted offline model (no MCP server is
  started); its basic-recall fallback is a labelled keyword match.
- Setup, model storage, key import, Test connection and the runtime status are
  simulated: downloads tick to 100 % in about 3 s, the microphone meter plays a
  canned curve (the microphone is never opened), the trial returns a fixed
  transcript, key import scans a fixed example environment, Test connection
  answers OK after 400 ms without a socket. Each simulated result carries a
  "Simulated" token. Settings → Advanced has a sandbox-only selector that steps
  Home and the sidebar through every runtime state.
- The settings assistant is the real native agent over the sandbox files with a
  scripted offline chat client ("turn off sounds", "casual tone", "hold right
  control", "add Kubernetes").
- `--engine` is refused: no microphone, keyboard listener, engine or HTTP server
  is ever started in a sandbox.
- A permanent banner and the window title say "Sandbox".

## Single window and page routing

One window runs per mode and data folder. The lock is an OS advisory lock
(`lf_runtime::singleinstance`, held for the whole process, so a crash never
leaves a stale lock and nothing compares PIDs). A second launch writes its page
(or `Setup`) with `lf_ui::hub_route::RequestFile` (whitelisted page ids, atomic
tmp + rename, per-consumer claim, 20 s TTL) and exits 0; the open window raises
itself and navigates within 250 ms. A request that arrives while the setup
overlay or a dialog is open is applied when it closes. If the owner exits between
the lock attempt and the hand-off, the new launch takes the lock and opens the
window itself, so a launch is never lost. The request file has one slot: two
launches within the same 250 ms poll leave only the later page (last wins).

| Mode | Lock and request directory |
|---|---|
| Real | `~/.localflow/desktop/` (`main-app.lock`, `page-request.json`) — separate from the legacy Hub's `~/.localflow/main-app.lock`, so `lf-hub` and the Python Hub keep their own routing. The default macOS app keeps this namespace too; `lf` reaches it by running `lf-desktop --handoff`. Dictation itself is serialised by the shared `~/.localflow/localflow.lock` |
| Sandbox | `<sandbox dir>/desktop-instance/` — kept by `--sandbox-reset`, which is refused while that sandbox is open |

## Setup wizard

**Run setup** on Home's checklist, **Run setup again** in Settings → General,
`--setup`, `--page setup`, a routed `Setup` request or a first launch open a
full-window, seven-step wizard: Checkup, Microphone, Speech model, Cleanup,
Shortcut, Try it, Review. It is built on `lf_ui::setup_flow` (`initial_choices`,
`run_checks`, `available_stt_models`, `recommend`, `config_update`) and
`lf_ui::setup_backend::FlowModelBackend`.

- Nothing is written until **Apply and finish**. Apply reloads the config under
  `config_write::with_lock` and writes only the fields the user changed since
  setup opened, so other edits — including newer values of setup fields the
  user left alone, such as other shortcuts or the recording limit — are kept. A
  changed field that was also changed elsewhere is reported as a conflict and
  nothing is saved; applying again replaces it explicitly. A failure keeps every
  choice. Closing keeps the draft for the session (Home then offers **Resume
  setup**).
- The microphone opens only after **Test microphone** (a metering stream; no
  audio is kept) and is released on leaving the step, Back, closing, the window
  losing focus (also while the device is still opening — press Test again after
  a permission prompt), or quit. The trial records at most 5 s after the model
  loads, is cancelled by the same events, keeps "Try again" disabled until the
  cancelled worker has returned, never writes History and never pastes.
- The Linux checkup adds the global-shortcut session (X11 / Wayland) and the
  paste helper (`xdotool` / `wtype`).
- Cleanup: **With Ollama** (Ollama models, pulled on request) or **No
  cleanup**; when a remote provider is active the choice is **Keep ‹provider›**
  or **No cleanup** — switching provider stays in Models & keys.
- Start at login: in the default macOS app the Review step shows **Start at
  login** On/Off (on by default on a first run, otherwise the login agent's
  current state) and Apply installs or disables the agent afterwards; a
  failure there leaves the setup saved and says "Setup saved, but start at
  login couldn't be changed: …". Everywhere else it is never changed here
  (macOS: `lf agent install/uninstall`).
- Downloads, the trial and model deletes are refused while a runtime reports it
  is recording or transcribing.
- **Default build:** the microphone test works; speech inspection, download and
  the trial say they need `--features runtime` (choices are still saved).
  **Runtime build:** they run for real against the Hugging Face cache.

## History retry

- **Retry** (secondary to Copy) appears for dictations with saved audio. It
  transcribes the clip again through the shared `process_clip` pipeline with the
  current settings, this window's dictionary, snippets and commands, and the
  row's own app (for its style). A failing cleanup provider keeps the
  uncleaned text, as in live dictation.
- Only the installed configured model is used; Retry never downloads, never
  picks another model and never starts dictation, the microphone or the
  shortcut listener. On macOS it runs in the speech helper with a cache-only
  load request (a helper without that support refuses before loading).
- Success replaces that row's status, text and word count in place (an atomic
  conditional update: a row deleted, cleared and reused, or edited meanwhile is
  left alone) and shows a short toast. Nothing is pasted or copied, `last.txt`
  is untouched and no clip is pruned.
- One retry runs at a time per process; the button reads **Retrying…** and stays
  focusable, and repeat presses are ignored. A failure stays as a banner on that
  row with **Try again**. Closing waits briefly for a retry and says it can't be
  interrupted.
- **Default build:** Retry is disabled with the rebuild hint. **Sandbox:** a
  labelled simulation (see Sandbox above).

## Models & keys

- **Speech → Models on this computer:** each catalogue model for this machine
  shows Not downloaded / Downloading (progress, Cancel) / Failed (Retry) /
  Downloaded (Use) / In use. Opening the tab inspects local speech-model files
  and asks the configured Ollama for its model list (one HTTP request); no model
  file is downloaded until you click Download. Stored model folders (from
  `lf_stt::model_storage`) can be deleted after a confirmation; the selected
  model and models leased by a running LocalFlow (`stt_lease`) are protected,
  and protection is re-checked at delete time. Use on a model that isn't
  downloaded saves the choice and says it isn't downloaded. Default builds show
  why these actions need the runtime feature.
- **Providers → Import keys…:** scans the environment (on click) or a chosen /
  typed `.env` file (literal `NAME=value` lines only), lists one row per key with
  provider, source variable and "Replaces saved key", defaults from
  `models_layout::import_states`. Key values are never shown, logged or put in
  messages. Importing never changes the active provider. A provider whose key
  comes from `LOCALFLOW_PROVIDER_KEY_<ID>` can't be imported (the saved key would
  never be used).
- **Test connection** (Cleanup tab and provider rows): only on click, on a
  background thread, with a 10 s timeout. The provider in use is tested as
  configured: it is built by the runtime's own factory
  (`lf_providers::factory::build_llm`, so the configured endpoint, model and
  endpoint-bound key are used) and asked for its model list (`healthcheck`:
  Ollama `GET /api/tags`, OpenAI-compatible list models). Other provider rows
  are tested as their preset with the saved key through
  `ProviderKeys::test_llm` (the same model-list probe). No prompt or user text is
  sent. The result is one of the three fixed sentences from `lf_providers::keys`.
- A key save or provider switch closes its editor only if that same editor is
  still open and nothing new was typed into it; an editor reopened or edited
  while the change was saving keeps its draft and shows the result.

## Agents

Agents starts tasks on coding agents (cloud or on this computer) through
LocalFlow's agent service (`agents-api v1`, the Python server). Everything is
provider-neutral: providers, their keys and their capabilities come from
`GET /api/agents/providers`. A service without the agents API (404, or the Rust
server) shows none of this.

### Settings → Agents

The **Agents** tab (after Meetings) is shown whenever the service speaks agents
v1, on or off: it is where the feature is turned on. Every row is written
through the service (`PUT /api/config` with `{"agents": …}`, and the agents
routes), never straight to `config.toml`, so the window and the service never
disagree.

- **Agents** switch (`agents.enabled`). Turning it on shows the Agents page in
  the sidebar at once; turning it off never stops running sessions.
- **Providers:** one row per provider with its status (Connected, Not connected,
  Needs sign-in, Offline) and the service's own detail line. **Check** runs a
  deep check on that row only (up to 20 s; the rest of the tab stays usable).
  **Add key…**, **Replace key…** and **Remove key…** edit the provider's keys:
  - The key field is masked, keeps no undo history and overwrites its buffer
    when cleared or closed. On Save the key is moved out of the field, trimmed
    (a pasted newline is not part of the key), and sent in one request body
    (`PUT /api/agents/providers/{id}/secret`). It is stored in your system
    keyring by the service and never shown again. The value is never logged,
    toasted, put in an error or written by the sandbox.
  - If the keyring isn't available, nothing is saved and the tab says so.
  - In `--sandbox` keys are presence flags in memory only.
- **Defaults:** the default provider and default workspace (used when a task
  doesn't name one).
- **Workspaces:** `agents.repos` folders agents may work in (a name and an
  absolute folder; **Choose…** picks one). Removing the default workspace also
  clears the default in the same write. Removing only forgets the folder; its
  files are untouched.

Keys, workspaces and triggers can be prepared while Agents is off.

### Voice triggers

The **Voice triggers** section (Settings → Agents) holds hot-command rules: say a
trigger (2 to 6 words) at the very start of dictation to start an agent instead
of typing. Anything that doesn't match is typed as usual.

- The **Voice triggers** switch (`agents.hot_commands`) needs Agents on.
- Each trigger picks an agent, a workspace (or the default one), a task
  (`{prompt}` is replaced by what you say after the trigger; without it the same
  task is sent every time) and a shortest task (shorter requests are typed as
  normal dictation). Saying "in {workspace}" right after the trigger picks a
  workspace.
- Saves send only the fields that changed. Overlapping triggers (including
  Snippets triggers) are refused by the service with its reason under **Say**.
- **Try it** tests a sentence against your *saved* triggers
  (`POST /api/agents/hot-commands/test`); nothing is started.

### Needs-input badge and toast

While Agents is on, the sidebar's Agents row shows how many sessions need your
input (running sessions never count). When another page is shown, a session
that newly needs input shows one toast, "{Provider} needs your input", with
**Open**. The window keeps at most one `/changes` long-poll open: the Agents page
while it is shown, otherwise a small watcher that knows session ids only.
Agents status is asked when the service's health or the config changes, when
the window is activated and after writes, never on a timer.

### Agent launcher shortcut

The launcher is its own small window: `lf-desktop --agents-launcher` opens it
(pressed again while open, it closes). LocalFlow doesn't register a global
shortcut for it yet, so bind that command in your system's keyboard settings:

- **macOS:** create a Shortcuts app shortcut (or an Automator Quick Action) that
  runs the shell command `lf-desktop --agents-launcher`, then give it a key in
  System Settings → Keyboard → Keyboard Shortcuts → Services (or Shortcuts).
- **GNOME:** Settings → Keyboard → View and Customise Shortcuts → Custom
  Shortcuts → **+**, with the command `lf-desktop --agents-launcher`.
- **KDE Plasma:** System Settings → Shortcuts → Add Command.
- **Sway / i3 / Hyprland:** `bindsym $mod+Shift+a exec lf-desktop --agents-launcher`
  (Hyprland: `bind = SUPER SHIFT, A, exec, lf-desktop --agents-launcher`).
- **Windows:** make a desktop shortcut to `lf-desktop.exe --agents-launcher`
  and set its **Shortcut key** in Properties.

Use the full path to `lf-desktop` if it isn't on your `PATH`. Add `--sandbox`
(and the same `--data-dir`) to try it against the sandbox. On Wayland this is
also the permanent answer: compositors don't let apps grab global keys.

## Settings assistant

"Tell LocalFlow what to change" sits above the Settings tabs (collapsed by
default). It uses `hub_settings::SettingsPageState` and the native settings agent
on this window's explicit config, dictionary and undo files (loopback Ollama
only). Preview runs on a worker; **Apply** and **Undo** run through
`settings_worker::dispatch`. A preview made stale by any settings change can't be
applied; an apply the agent refuses keeps the preview and shows why; Undo skips
(and lists) settings that changed since. Secret-looking tokens in model output
are masked. The manual Settings rows are unchanged.

## Appearance

Settings → General → **Appearance** picks System, Light or Dark (default
System, which follows the OS light/dark setting live). The choice applies to
every open window at once and is stored on its own in `appearance.json` in the
window's instance directory (`<localflow dir>/desktop/`, or inside the sandbox
directory), never in `config.toml`. A missing or unreadable file means System;
if saving fails, the row says so and the choice still applies for the session.

## Runtime connection

The app reports what it finds:

- **Local service.** It checks `GET http://{[server] host}:{[server] port}/healthz`
  (default `127.0.0.1:8756`) every 5 s on a background thread. When the service
  answers, Ask (`/api/recall`), Meetings (`/meeting/*`) and Prompts (the prompt
  queue API) work through the existing `lf_ui::backends::http` adapters, with the
  `X-Localflow-Token` header. When it doesn't answer, those pages show "LocalFlow's
  local service isn't running at …" with **Try again**. They never show empty data
  as if it were real. Start the service with `localflow` (the desktop runtime) or
  `lf serve`.
- **Dictation.** Home and the sidebar read `~/.localflow/status.json` every second
  (and this window's engine, when it runs one). Protocol 2, written by the Rust
  runtime, keeps `state`/`since`/`pid` and adds `protocol`, `instance`,
  `heartbeat` (every 5 s), `listener` (`starting` → `ok` only after the platform
  accepted the keyboard listener; `denied` / `dead` / `unsupported` when it failed
  or stopped), `session`, `mic.configured` / `mic.observed` and `warnings`. States:
  Not running, Starting, **Shortcut listening** (protocol 2 + listener ok + fresh
  heartbeat + proof the file belongs to the *current* runtime: either this
  window's own engine, whose live `RuntimeHandle` reports the file's `instance`,
  or — for an external runtime — the file's PID actually holding
  `localflow.lock` (kernel `/proc/locks`, device + inode, without taking the
  lock) *and* the file's `lock` identity matching the lock file's current
  acquisition), Recording, Transcribing, Needs attention, Not responding (dead
  PID, a lock that is free or held by another process, a file from an earlier
  lock acquisition — same-process restart or recycled PID — or a heartbeat older
  than 15 s) and status limited (the Python runtime and older Rust builds
  still write protocol 1, which is never shown as ready). Without a usable file
  Home claims only what it can prove: a missing file is Not running unless
  its own proven runtime is starting or another process holds `localflow.lock`
  ("Another LocalFlow handles dictation"). Without ownership proof, an unreadable
  file is "LocalFlow's status can't be read"; a reported status with unverifiable
  ownership is "status limited". While this window's
  engine is starting, or runs but hasn't published its own instance yet, Home
  says Starting whatever an older file claims. Limitation: on macOS an
  *external* runtime's lock owner can't be read without taking the lock (flock
  locks report no owner PID through `F_GETLK`), so an external runtime there
  stays "status limited"; this window's own engine is verified by its
  instance. On btrfs subvolumes `stat` and `/proc/locks` report different
  devices, so an external runtime there shows as not responding (never ready).
  "Shortcut listening" is the strongest claim: the microphone and speech model are
  checked when dictation starts, and the configured and observed microphone are
  shown separately. `/healthz` is a separate "Local service" line and never
  changes the lead or the sidebar dot.
- **Engine** (`--features runtime` + `--engine`, or the default macOS app;
  never in the sandbox): Home shows
  **Start here** / **Stop**. It reuses `lf_ui::embedded::EmbeddedRuntime` on
  LocalFlow's own data, starts only on that click (the default macOS app also
  starts it by itself once, see [owner mode](#default-macos-app-owner-mode)),
  only with dictation on and
  setup done, and never when another process is *proven* to hold
  `localflow.lock` (that runtime is left alone and never stopped from here). A
  PID recorded in `status.json` or the lock file alone, or a lock owner that
  can't be read (macOS), never blocks Start; the engine's own lock decides.
  Closing the window (in the default macOS app: quitting; closing only hides
  it) asks first, then stops only what this window started
  (engine, model downloads) on a background thread with bounded waits. While it
  stops, a "Stopping LocalFlow…" cover blocks clicks, keyboard shortcuts, page
  routing from a second launch and the setup wizard. Right before the window
  closes, running downloads, an in-flight model deletion and pending settings or
  key writes are checked again (not from the earlier snapshot); late work keeps
  the window open with the reason. If stopping isn't confirmed (still stopping,
  or the engine failed while stopping) the window stays open, keeps ownership,
  and says so: Cancel keeps it open (close again to retry), **Quit anyway** ends
  the app without waiting.
  If the shortcut listener dies while recording, held keys are treated as
  released: a hold recording ends normally and is transcribed, while a
  hands-free/toggle or command recording is discarded instead of left running.
- **Store-backed pages** (Home, History, Dictionary, Snippets, Style, Settings,
  Models) work without the service.

## Linux global shortcuts

The Rust runtime (`lf-input`) now listens on **X11** with listen-only XInput2 raw
key events through the pure-Rust `x11rb` connection: no grab, no subprocess, no
root, `input` group or `/dev/input` access. It feeds the existing `KeyboardHub`
(hold-to-talk including a bare modifier key-up, toggle and chords, left/right
modifiers, auto-repeat suppression), releases held keys when it stops, and
re-reads the keymap on `MappingNotify`. It requires the server to agree to
XInput 2.1 or newer (before 2.1, raw events stop during another client's grab,
which could lose a release); older servers get an explicit "unsupported" with
the reason. Key events are never logged and no text
is collected. **Wayland** sessions (`WAYLAND_DISPLAY`, even with XWayland) are
reported as unsupported with the reason — compositors don't let apps see keys
pressed in other apps — instead of claiming XWayland coverage. A session without
a display is unsupported too. Pasting still needs `xdotool` (X11) or `wtype`
(Wayland); Home and the setup checkup say when it's missing. macOS keeps its
CGEventTap and Input Monitoring checks; the listener is reported ready only
once the tap is installed with Input Monitoring granted (otherwise it stays
"starting" next to the permission warning).

## Keyboard

| Keys (Ctrl on Linux, Cmd on macOS) | Action |
|---|---|
| Ctrl+1 … Ctrl+9, Ctrl+0 | Go to sidebar destination 1–10 |
| Ctrl+K or Ctrl+F | Focus the page's search or filter field |
| Ctrl+N | New snippet, new word or new question |
| Ctrl+, | Settings |
| Tab / Shift+Tab | Move focus. Every control is a tab stop with a visible 2 px ring |
| Enter / Space | Activate the focused button, switch, segment, row or menu item |
| Up / Down | Move between sidebar pages (when the sidebar is focused), history rows, or menu items |
| Delete, Ctrl+C | Delete (with confirmation) or copy the selected History entry |
| Escape | Close the dialog, menu or toast, close the setup wizard (the draft is kept), clear the History search, or stop a running Ask question |
| Ctrl+Q / Ctrl+W | Quit (waits for pending writes) / close the window (the default macOS app hides instead and keeps running) |

Text fields handle Unicode graphemes, IME composition, mouse and keyboard selection,
word movement, clipboard and Ctrl+Z undo. Masked key fields have no undo history and
no copy. Multi-line fields soft-wrap and grow up to a row limit. Past the limit they
scroll: the view follows the caret while you type or move, the mouse wheel scrolls,
and clicking or dragging into scrolled text selects the right characters. The
editing state is GPUI-free (`ui/text_edit.rs`) and unit-tested with long
multi-line Unicode text.

Confirmation dialogs move focus to **Cancel**. Tab and Shift+Tab stay inside the
dialog, and Escape cancels without running the action. Navigation and the
search and new-item shortcuts are blocked while a dialog is open, and focus
returns to where it was when the dialog closes.

## Ask and LocalFlow's MCP tools

Ask answers with the model configured on the Models page, which calls
LocalFlow's own read-only [MCP server](../../docs/recall-and-mcp.md#mcp-server-for-agents)
(`search_dictations`, `get_dictation`, `search_prompts`, `get_prompt`). Each call
is shown inline as a card with its name, arguments, status (Running, Done or
Error) and, when expanded, a preview of the result. Follow-up questions send
the last three answered turns as context.

- **Finding the server.** `LOCALFLOW_MCP_BIN` may be set to an absolute path to
  `localflow-mcp`. When it is set, nothing else is tried. An absolute path that
  doesn't exist counts as not installed; any other unusable value (relative, a
  directory, or not executable) is an error, and
  `LOCALFLOW_MCP_BIN=off` turns the tools off. Without it, Ask looks beside the
  `lf-desktop` executable and then in the absolute `PATH` directories for
  `localflow-mcp`. The server is
  started without a shell, with fixed arguments, from its own directory, and
  with stderr discarded. A relative `LOCALFLOW_CONFIG` is made absolute against
  the desktop's working directory first, so the server reads the same config
  file (if that fails, the server isn't started and basic recall answers).
- **Only the four tools.** A tool is used only if `localflow-mcp` marks it
  read-only and advertises the expected input schema. Arguments
  are checked locally (types, enums, 200-character strings, `limit` at most 10).
  The model can't run commands, open files or reach URLs. The server's own
  instructions and tool descriptions are never given to the model. Tool results
  are passed as fenced data that the model is told not to follow. Card text is
  masked for credential-like strings, and tool data is never logged.
- **Time filter.** "Past week" and "Past month" always set
  `search_dictations.since` to `7d` / `30d`, the same values `/api/recall`
  uses. The model can narrow the range with `until` but can't widen it. Work
  prompts have no date filter, so the prompt tools aren't offered while a range
  is selected, and only dictations returned by a search can be opened.
- **Sources.** The tools search dictations and work prompts. Meeting
  transcripts and notes are searched only by basic recall, and the Sources
  tokens show which set is in use.
- **Model and privacy.** The provider is built like the service's recall model
  (`build_llm` with the configured provider, endpoint, endpoint-bound key and
  `num_ctx` 8192), from the desktop process. With a cloud provider, the tool
  results shown in the cards (dictations and work prompts) are sent to it, as
  the note under the composer says. Ask never switches to another model.
- **Limits.** Each question has one 180-second deadline, started before the
  server is looked for. Everything below is also capped by what is left of
  it: starting the server and `initialize` (5 s per candidate), `tools/list`
  (5 s), each tool call (15 s), each model request (at most 60 s, set per
  request as the provider's HTTP timeout) and the basic-recall fallback's
  `/api/recall` request (otherwise 300 s). When the deadline passes, the
  running tool card ends as "Ran out of time" and the answer says Ask ran out
  of time; basic recall is not started then (nor with under a second left).
  The tools check when the page opens keeps its own 5 s caps. At most 6 model
  completions per question (the last
  one may only answer, and no extra completion is made after it) and 8 tool
  calls. Replies are capped at 800 tokens (OpenAI o-series and GPT-5 models,
  also as `openai/o4-mini`, `openai/gpt-5-mini` and the like, get 4,096 in
  total, since their cap also counts hidden reasoning), a JSON-RPC line at
  1 MiB, and the result text of one call at 6,000 characters. Each model
  request also caps all tool result text it resends together at 8,000 UTF-8
  bytes (after `<` and `>` are neutralised, cut markers included), filled
  newest first: the latest result gets all of it except the space the earlier
  results' excerpts take (at most 500 bytes each and 2,000 together), so a
  short latest result is sent whole; the call tags, arguments and
  statuses are always sent in full and in order. This bounds the results,
  not the whole prompt: the instructions, question, earlier turns and call
  metadata come on top, so it is not a token ceiling. Ollama `num_ctx` is
  8192.
- **Fallback.** If the server is missing, turned off or fails to start, or
  stops responding during a question, Ask answers with basic recall
  (`/api/recall`, as before) and says so under the answer. The indicator next
  to the time filter distinguishes "Tools not installed", "Tools off" and
  "Tools unavailable"; click it to check again. A model error is shown as an
  error, never retried on another model.
- **Warning banner.** The tools (started from the desktop process) don't need
  the local service, and basic recall doesn't need the tools, so Ask warns only
  when neither can answer: the tools are not installed, off or failed **and**
  the service's health check reported it offline. Nothing is shown while
  either check is still running, when the tools are connected, or when the
  service is up. "Try again" checks both again. Send stays enabled either way;
  the question reports what actually answered.
- **Stop.** Stop (or Escape) discards the running answer and puts the question
  back in the composer. Every wait checks the stop flag every 100 ms, and the
  server (with its process group on Unix) is killed and reaped. A model request
  already in flight can't be interrupted. Its result is dropped, and the worker
  exits within that request's timeout.
- **Focus rings.** On Ask, the neutral 2 px ring shows after Tab or Shift-Tab
  and hides on the next mouse press on the page. A click still focuses (the
  composer shows its caret) but draws no ring or focus edge. Other pages show
  the ring on any focus.

## Known limitations

- GPUI 0.2.2 doesn't publish an accessibility tree, so screen readers can't read
  the app. Keyboard and visual focus work.
- **Interactive macOS QA:** hidden start (`--background`), hide on close,
  reopen, the menu bar item while hidden, autostart, start at login, and
  dictation with a real microphone in `lf-desktop` on macOS are covered by unit
  and CI fixture tests rather than hands-on macOS hardware QA.
- The first autostart may fail once before microphone, Accessibility or Input
  Monitoring permission is granted; press **Start here** on Home afterwards.
  There is no automatic retry.
- The engine runs only on LocalFlow's own data folders and only in builds made
  with `--features runtime` (all packaged builds are).
- Wayland global shortcuts are not possible (see above). On Windows, the
  packaged tray and global hotkeys are verified by CI unit/launch checks rather
  than interactive hardware QA.
- The macOS app is ad-hoc signed only (no Developer ID, notarization or
  Gatekeeper approval). macOS is expected to ask for its permissions again at
  every upgrade.
- Before tagging a release, the README one-liner points at a tag that doesn't
  exist yet and fails; see `docs/releasing.md`.
