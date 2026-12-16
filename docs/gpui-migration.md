# Native GPUI app: integration status and cutover plan

`rust/lf-desktop` is a native GPUI front end over LocalFlow's existing stores and
local service. This file is for developers. It records what the app does today,
what it doesn't do yet, what was and wasn't verified, and the checks that must
pass before the legacy windows can be retired. Build and run commands are in
[`rust/lf-desktop/README.md`](../rust/lf-desktop/README.md).

**Current state: the default macOS app (default-installer integration, macOS
only); a preview package elsewhere.** On macOS, `install.sh` now installs
`lf-desktop` as `~/Applications/LocalFlow.app` (`com.cortexrnd.localflow.app`,
`CFBundleExecutable=lf-desktop`, `LocalFlowRuntime=rust`), from the prebuilt
`LocalFlow-<ver>-macos-{arm64,x86_64}.tar.gz` release archives listed in the
release's single `SHA256SUMS`. That app owns dictation: it starts the Rust
runtime by itself once LocalFlow is set up, keeps running in the menu bar when
its window is closed, and manages start at login (its login agent runs
`lf-desktop --background`). The AppKit `lf-hub` is no longer the default; it is
installed only with `LOCALFLOW_UI=legacy bash install.sh` (built on the Mac, as
before) and stays the app for screen-reader users. `lf hub`, `lf phrases`,
`lf setup`, the Setup page and first run open the default app's own windows and
wizard on such an install, because its native engine is the runtime that
dictates. Details: the [Default-installer integration](#pr-boundaries) row and
[macOS default app: verified and not verified](#macos-default-app-verified-and-not-verified).

Linux and Windows are unchanged. PR 3 added a separate, opt-in preview package
and installer (`scripts/install_gpui_preview.sh`), which no Linux or Windows
installer ships. Scope 4a (PR 66) let the three `lf` window commands open it
when asked, with a legacy fallback, and made `lf-hub` on Linux (which had no
UI) open it. Scope 4b made GPUI the CLI default for configured `lf hub`, bare
`lf phrases` and `lf-rs hub` windows only, for users who have installed the
preview package themselves (or set `LOCALFLOW_DESKTOP_BIN`) and whose active
config file carries the setup marker. There, `lf setup`, the Setup page and
first run stay on the legacy wizard and windows by default, because the native
wizard configures the native engines while the Python runtime owns dictation
(see the 4b row). With nothing installed (on Windows the preview is the
unzipped `LocalFlow Preview` folder in `%LOCALAPPDATA%\Programs\`), and with
`LOCALFLOW_RUNTIME=python` on any platform, those commands open the legacy
window quietly, as before. The macOS Preview package (`LocalFlow Preview.app`)
is no longer built or published; on macOS `scripts/install_gpui_preview.sh`
only removes an old one. `lf-hub` on Linux, the direct Python window
dispatchers, the Python runtime and the stores are unchanged. Source installs
(`install.sh` from a checkout or with `LOCALFLOW_REF`, and macOS `setup.sh`)
have the same `lf`. This does not retire the legacy windows (step 5).

## PR boundaries

The migration is staged so that each PR can be reviewed and reverted on its own.
Each PR leaves every existing entry point working.

| PR | Scope | Status |
|---|---|---|
| **1. Parallel GPUI front end** | Standalone crate `rust/lf-desktop` (pinned `gpui = 0.2.2`, own `Cargo.lock`, outside the `rust/` workspace). One token and component layer. Library and config workflows connected to the real stores. Ask, Meetings and Prompts over the existing local HTTP service. Isolated persistent `--sandbox`. Controller, store and editing tests. Additive `gpui.yml` CI (Linux full, macOS type-check). `scripts/run_gpui.sh` | Done |
| **2. Runtime and global-input parity** | Native setup wizard over `lf_ui::setup_flow` / `setup_backend`. Speech-model storage. Settings assistant through `settings_worker`. Key import. Test LLM. A runtime status signal (listening, input device, warnings) to replace HTTP reachability. Linux global hotkeys in the Rust engine. Single instance and `page-request.json` routing. Optional engine mode behind `lf-ui --features runtime` | Implemented; verified by unit, sandbox and CLI subprocess tests and simulated CI. Reviewed interactively on Linux and Windows (2026-11-24) and macOS arm64 (2026-11-28) for gate 1. Real-microphone and dictation runtime QA not done, nor the other items listed as not reviewed under gate 1 (UI probing on the VM was waived by the owner) |
| **3. Packaging** (PR 65, merged) | Additive preview packaging: `scripts/build_gpui_package.sh` builds a release `lf-desktop` with `--features runtime` and its bundled Sherpa-ONNX/ONNX Runtime libraries for Linux x86_64 (`ubuntu-22.04`) and macOS arm64 (`macos-latest`) and x86_64 (`macos-15-intel`), natively in `gpui-package.yml`. `scripts/verify_gpui_package.sh` checks the extracted archive (library closure, relative search paths, glibc/libstdc++ floor, ad-hoc signatures). Separate `LocalFlow Preview.app` (`com.cortexrnd.localflow.desktop-preview`, no `LocalFlowRuntime` key, no login agent). Dedicated `scripts/install_gpui_preview.sh` (checksum-verified, transactional, owns only preview paths). Tag-only publishing with its own `SHA256SUMS-gpui-preview`. `lf-desktop --speech-helper` for the macOS same-executable speech helper. Per-distribution libraries in the README. (Since the default-installer row below, macOS builds the default `LocalFlow.app` archive instead of `LocalFlow Preview.app`; the Linux and Windows preview packages are unchanged) | Done. Linux package built and smoke-installed on the VM; fixture tests for builder/installer/publisher. All three `gpui-package.yml` legs (Linux x86_64, macOS arm64, macOS x86_64) build the release package, verify it, re-verify it outside the checkout and smoke-install/uninstall it in a temporary HOME, running `lf-desktop --version`; macOS x86_64 relocation and signing are verified only by its CI leg, while macOS arm64 was also checked by hand (below). The Linux x86_64 package was installed, launched, reinstalled and uninstalled by hand (gate 5), and the Windows zip was unzipped and run by hand (gate 5). The macOS arm64 `v0.2.3` package was installed with the default download, launched, reinstalled and uninstalled by hand, with permission and Gatekeeper checks (gate 5); macOS x86_64 has CI only, the app is ad-hoc signed and not notarized, and no macOS version-to-version upgrade was possible. `install.sh` and every launcher default unchanged |
| **4a. Opt-in launch** (PR 66, merged) | `localflow/desktop_launch.py`, called only by `lf hub`, bare `lf phrases` and the `lf setup` window: `--gpui` / `--legacy`, then `LOCALFLOW_UI=gpui\|legacy`, then `DEFAULT_UI = "legacy"` (no config key). Discovery only after a GPUI selection: absolute `LOCALFLOW_DESKTOP_BIN`, else only the preview installer's package (manifest name / bundle id checked). Bounded `--help` probe for the `--page`/`--setup` interface and the `EXIT STATUS (launch-status: 1):` line; `lf-desktop` now exits 1 when no window can open (it used to exit 0), so Scope 3 packages, which lack the line, must be updated before `lf` or `lf-hub` will open them. Closed argv, detached, 1.5 s startup watch; exit 0 is a hand-off. `lf hub` / `lf phrases` open the preview only once LocalFlow is set up (the active config has the setup marker), so they never show its first-run wizard; only `lf setup --gpui` does. Any failure (including not set up yet): one notice, then the legacy window once. `LOCALFLOW_SANDBOX` with a GPUI selection is refused (no fallback). `lf-hub` on Linux `exec`s the preview through the same rules (`lf_ui::desktop_launch`). Details: [`rust/lf-desktop/README.md`](../rust/lf-desktop/README.md#opening-it-from-lf-step-4a) | Implemented; unit and fake-executable subprocess tests (Python and Rust, temporary HOME, no GUI). Not exercised against a real window or on macOS hardware (GUI probing waived by the owner) |
| **4b. Default-launch promotion** (merged, conditional default only; on macOS superseded by the default-installer row below) | `DEFAULT_UI = "gpui"` in `localflow/desktop_launch.py` and `rust/lf/src/desktop_launch.rs`; selection order: `--gpui`/`--legacy`, then `LOCALFLOW_RUNTIME=python` (legacy, explicit, no notice, never looks for the preview; any other value ignored), then `LOCALFLOW_UI`, then the default. Windows is supported: the owned package is `%LOCALAPPDATA%\Programs\LocalFlow Preview\lf-desktop.exe` (the unzipped `LocalFlow Preview` folder, `MANIFEST.json` name `localflow-preview`; `LOCALAPPDATA` when absolute, else `<home>\AppData\Local`), an explicit `--gpui` with nothing there prints a Windows-specific not-installed notice, and the window starts in its own process group. When GPUI comes only from the default (no flag, no `LOCALFLOW_RUNTIME=python`, blank or unset `LOCALFLOW_UI`), the legacy window opens quietly with no discovery, probe or sandbox check, in this order: for a setup request (`lf setup`, the Setup page; nothing is read); on an unsupported platform, or with no `LOCALFLOW_DESKTOP_BIN` and nothing at the preview package root (or no usable HOME); and on first run, i.e. no active config file with the setup marker of `main_app.is_configured` / `lf_ui::hub_route::configuration_marker` (`[setup] version > 0` or an explicit `stt.provider`/`stt.model`; only the active config file, which is all `lf-desktop` checks, not the legacy flat fallback, so a `~/.localflow.toml` the Python CLI's own config load already migrated is an active config like any other, while one whose migration was deferred or failed leaves no active file and stays on the legacy window, which handles that migration as before; missing, unreadable or malformed counts as not set up; read-only, the launcher never migrates or writes; `LOCALFLOW_CONFIG` honoured; the launcher's checks are quiet, but the Python CLI still loads config when it starts, as before, so its existing load errors and warnings come before route selection: a malformed config can error before any launch and an unversioned one can already warn), because `lf-desktop` opens its own first-run wizard even for a page. The native wizard offers and writes models the native engines can run, not necessarily the Python runtime (for example Parakeet on a source macOS install without `parakeet-mlx`), and its downloads and trial prepare whisper.cpp files rather than Python's faster-whisper model, so a passing native trial says nothing about Python dictation. Only a configured Hub / phrases window remains: anything else is a candidate and takes exactly the 4a path: a not-owned or malformed root, a missing executable, a bad override, an old (Scope 3) package, a failed probe, spawn or early exit each print the existing notice once, then open the legacy window once; exit 0 is a hand-off. `LOCALFLOW_DESKTOP_BIN` alone now takes effect on Linux, macOS and Windows. `LOCALFLOW_SANDBOX` with a candidate on a configured Hub / phrases window is refused before any probe; for setup, first run or with nothing installed it keeps its legacy behaviour. Explicit `--gpui` / `LOCALFLOW_UI=gpui` keep the exact 4a path, including its set-up check: an explicit Hub / phrases window before setup is probed, prints the not-set-up notice and opens the legacy window; only `lf setup --gpui` opens the native wizard, with the model compatibility limits above. Explicit `--gpui`, `--legacy`, `LOCALFLOW_UI` and every notice are unchanged. Not changed: `lf-hub` (macOS AppKit, Linux), the direct dispatchers, package and bundle identities, trust files, stores, engine ownership and every installer's bytes (source installs run this CLI; their bare `lf setup` is a setup request and stays legacy). Rollback: `--legacy` or `LOCALFLOW_UI=legacy` per user; setting both `DEFAULT_UI` constants back to legacy restores 4a exactly | Implemented; unit and fake-executable subprocess tests in Python and Rust, with Python/Rust parity for implicit and explicit cases, temporary HOME, no GUI. The owner's acceptance for this PR is Devin's review plus a simulated GitHub CI run; native interactive QA is waived. Gate 8 is met; gates 1 and 5 were validated by hand on macOS arm64 on 2026-11-28 and their macOS portions are met, with the known limits and waivers recorded below. The launcher behaviour itself is verified only by fake-executable tests, not against a real window. At 4b no default installer shipped the preview, so it changed nothing for users who hadn't installed it; on macOS the default-installer row below changes that |
| **Default-installer integration** (this PR, macOS only; v0.2.6) | **Bundle and release.** `scripts/build_gpui_package.sh` builds `LocalFlow-<ver>-macos-arm64.tar.gz` / `-x86_64.tar.gz` (with a `.sha256`), single root `LocalFlow.app`: `Contents/MacOS/lf-desktop` (also the speech helper, `lf-desktop --speech-helper`), the Sherpa-ONNX and ONNX Runtime dylibs in `Contents/Frameworks`, `Contents/Resources/LocalFlow.icns`, and `Contents/Resources/macos_launchagent.sh`, a byte-identical copy of `scripts/macos_launchagent.sh`. `Info.plist`: `com.cortexrnd.localflow.app`, name `LocalFlow`, `LocalFlowRuntime=rust`, `LSUIElement=NO`, the three usage strings `lf-hub`'s bundle has, and `LSMinimumSystemVersion` computed from the binaries (13.0 or later). Ad-hoc signed with identifier `com.cortexrnd.localflow.app`. `scripts/verify_gpui_package.sh` now requires that identity, the marker and the helper (and refuses the preview identity). The tag's `release` job in `mac-installer.yml` publishes both archives under the one `SHA256SUMS` that `install.sh` trusts, after `scripts/mac_app_assets.sh` has checked them, as a draft that is published only once every asset is up ([`docs/releasing.md`](releasing.md)). No macOS Preview archive is built any more. **Installer** (`install.sh`). `LOCALFLOW_UI=gpui` (default) installs that archive for this Mac; `LOCALFLOW_UI=legacy` builds and installs the AppKit `lf-hub` as before; any other value exits 2 with `Invalid LOCALFLOW_UI: <v> (expected gpui or legacy).` before installing anything. `LOCALFLOW_APP_ARCHIVE` (with its sibling `.sha256`) installs a local archive, reported as not release-verified. Each upgrade keeps the previous `LocalFlow.app` and agent plist (and an old `LocalFlow Preview.app`, if moved) in `~/.localflow/app-backup/`; `--rollback` swaps the backup back in, so a rollback can itself be rolled back. The login agent is restarted with `macos_launchagent.sh restart-rust "$HOME/Applications/LocalFlow.app/Contents/MacOS/$app_exe"`. **Ownership** (`lf-desktop`). `capabilities::owns_dictation`: on macOS, an executable named `lf-desktop` inside a `.app` that ships the helper (`lf_ui::launch_agent::bundled_helper`) owns dictation; a legacy Preview bundle, the Linux/Windows preview and `cargo run` builds don't. The owner gets the engine without `--engine` (never in the sandbox, only in runtime builds); starts it once by itself when LocalFlow is set up and the window isn't opening setup, and after setup's Apply (no retry: a failure shows on Home with Start); hides on a window close or Cmd+W (window, menu bar item and engine keep running) while Quit keeps the confirm-then-stop path; shows its window again on a Dock click, `open` or a second launch (`on_reopen`, and a hand-off activates the app); and with `--background` (what its login agent passes) starts with the window hidden and the app not activated. `--handoff` only reaches an open window and exits 3 when none is open. Setup shows **Start at login** On/Off and applies it after Apply (a failure is reported as "Setup saved, but start at login couldn't be changed: …", the setup itself stays saved); Settings → **Launch at login** is a switch. Both go through `lf_ui::launch_agent::NativeLaunchAgent` (moved there from `lf_ui::mac`) and the bundled helper. Non-owners are unchanged. **Login agent and native detection.** `scripts/macos_launchagent.sh` treats `…/Contents/MacOS/lf-desktop` like `lf-hub`, writes `ProgramArguments` `[lf-desktop, --background]`, stops both sibling executables on `restart-rust`, has a new `stop-app APP`, and `restore-python` recognises an `lf-desktop` agent. `lf-desktop` is a native app/agent for `rust/lf/src/native.rs`, `localflow/appbundle.py` and `localflow/launchagent.py`, so the Python `setup install-app` / `agent install` paths keep refusing to overwrite it. **Launchers.** `localflow/desktop_launch.py` and `rust/lf/src/desktop_launch.rs` look first at `~/Applications/LocalFlow.app`, a candidate only when its `CFBundleExecutable` is `lf-desktop` (so a Python or `lf-hub` bundle there stays quiet), then at a legacy `LocalFlow Preview.app`. When the selected candidate is the owned default app (`com.cortexrnd.localflow.app`, `LocalFlowRuntime=rust`) and no `LOCALFLOW_DESKTOP_BIN` is set, setup and first run open its wizard, and a launch tries `lf-desktop … --handoff` first and, on exit 3, starts the app with `/usr/bin/open -a <bundle> --args …` | Implemented for macOS; Linux and Windows unchanged. Verified on Linux only, by unit and fixture tests: `lf-desktop` unit tests (owner rule, autostart and close decisions, argument combinations, `handoff_only`, login sync with a fake agent, Settings copy) and `rust/lf-desktop/tests/cli.rs` (`--handoff` exits 3 in an empty HOME without a window); `rust/lf-ui/src/launch_agent.rs` tests; `tests/test_gpui_packaging.py` (builder, verifier, `mac_app_assets.sh`, release workflow wiring under stubs) and `tests/test_rust_packaging.py` (agent helper with fake `launchctl`, `stop-app`, `restore-python`); `tests/test_desktop_launch.py`, `tests/test_audit_packaging.py`, `tests/test_appbundle.py` and the Python/Rust parity suite. To be checked by CI, not yet run on this tree: the macOS `gpui-package.yml` legs will build the archive and run the real `install.sh` with it in a temporary HOME (upgrade from a seeded `lf-hub`, backup, `--rollback` both ways, reinstall, `--uninstall`, `codesign`, plist and agent checks); that will be the only check on macOS, it runs without `launchctl` and without opening the app, and its result is not recorded here. **Not verified:** see [macOS default app: verified and not verified](#macos-default-app-verified-and-not-verified); in short, the promoted bundle has never been opened interactively on a Mac and dictation with a real microphone in `lf-desktop` on macOS has never been tested |
| 5. Legacy retirement | Remove the launch paths that are no longer used and the controller code duplicated from `lf_ui::mac` (done on macOS). Bundle Figtree. Screen-reader support once GPUI has an accessibility tree | Not started |

## Feature matrix (after PR 2)

Legend:

- **Works**: implemented against the real store or service.
- **Honest-off**: shown with the reason it can't be used.
- **Missing**: not in this PR. The existing app is still the way to do it.

| Area | Capability | lf-desktop | Data path | Existing path still available |
|---|---|---|---|---|
| Home | Dictation on/off | Works | `[dictation] enabled` through `config_write` | `lf dictation on/off`, `lf-rs dictation on/off/status`, Hub |
| Home | Runtime state (not running, starting, shortcut listening, recording, transcribing, needs attention, not responding, running/status limited), shortcut session line, configured vs observed microphone, warnings, local service as a separate line | Works from the runtime's own `status.json` (protocol 2: listener, session, mic, warnings, 5 s heartbeat) plus PID liveness and proof the file is the current runtime's: this window's engine matches the file `instance` its live `RuntimeHandle` reports (any platform); an external runtime must hold `localflow.lock` (Linux `/proc/locks`, device + inode, read-only) with a matching lock-acquisition identity. External runtimes on macOS, where the lock owner can't be read, show as "status limited". A missing file is "not running" unless another process is proven to hold the lock ("another LocalFlow handles dictation"); an unreadable file says the status can't be read. `/healthz`, config `enabled`, a live PID alone or a spawned thread never mean "listening". Protocol-1 writers (Python, older Rust) show as "Running · status limited" | `status.json`, `localflow.lock` | Python menu bar, `lf-hub` |
| Home | Stats, recent dictations, copy | Works | `HistoryStore::stats/recent` | `lf stats`, Hub |
| Home | Setup checklist with links to the right page, **Run / Resume setup** | Works. The Shortcut step is done only when a runtime reports its listener | config, history, runtime status | `lf setup` |
| Home | In-window engine Start / Stop | Works in `--features runtime` builds launched with `--engine`, and in the default macOS app without it (never in the sandbox). Only the default macOS app starts it by itself: once at launch when LocalFlow is set up and setup isn't opening, and after setup's Apply; a failure (for example before microphone permission) shows on Home with Start, without a retry. Every other build starts only on a click. Reuses `lf_ui::embedded::EmbeddedRuntime`; refuses only when another process is proven to hold `localflow.lock` (a recorded PID or an unreadable lock owner never blocks Start) and never stops it. Closing stops only this window's work behind a "Stopping LocalFlow…" cover that blocks input and routing, then re-checks downloads, deletions and pending writes right before closing | `EmbeddedRuntime` | `localflow`, `lf run` |
| Setup | 7-step wizard: checkup, microphone choice + level test, speech model choice/recommendation/inspection/download, cleanup, conflict-checked shortcut, bounded trial, review + apply | Works. Default build: mic test and all choices; inspection, download and trial say they need `--features runtime`. Runtime build: real. Apply writes only the setup sections under `config_write::with_lock`. Start at login: in the default macOS app the Review step shows it On/Off (on by default on a first run, otherwise the login agent's current state, as in `lf-ui`) and Apply then installs or disables the login agent, reporting a failure without undoing the saved setup; elsewhere it is left to `lf agent` | `setup_flow`, `FlowModelBackend`, `lf_audio` meter, `lf_ui::launch_agent` | `lf setup`, `lf-hub --setup` |
| History | Search (debounced, background), paging, details | Works | `HistoryStore::recent(limit, query, offset)` | `lf history`, Hub |
| History | Copy final or original text | Works | clipboard | Hub |
| History | Delete one, clear all (with confirmation) | Works | `HistoryStore::delete/clear` | Hub |
| History | Retry transcription | Works in `--features runtime` builds for dictations with a saved 16 kHz clip: the shared `process_clip` pipeline (current config, this data root's dictionary/snippets/commands, the row's app context, fail-soft cleanup) with only the installed configured model (cache-only; never downloads; macOS keeps the speech helper via a cache-only load request old helpers reject). When that native model isn't downloaded (a Python-only install, e.g. faster-whisper in the Hugging Face cache) or whisper.cpp has no such size (e.g. `distil-large-v3`), a real window (never the sandbox) instead runs the Python `lf history retry <id> --json` of this install (`LOCALFLOW_PYTHON` from the `lf` launcher, else an `lf` on `PATH`, else `~/.local/bin/lf` on Unix; never `lf-rs`) offline (`HF_HUB_OFFLINE=1`) with this window's config and data directory; it prints the result without changing anything and the window commits it the same way. It times out, is killed and reaped on close, and with neither model the error names both ways out (Models & keys, or `lf models download`). Updates only that row with an atomic conditional update (refuses a deleted, cleared-and-reused or edited row); no paste, clipboard, `last.txt`, pruning or config write. One job per process; a close waits briefly for it and can't interrupt it. Default build explains the rebuild; the sandbox runs a labelled simulation (no model, provider or key). Reviewed interactively on Linux, Windows and macOS arm64 (gate 1), with a generated WAV rather than a real recording | `lf_runtime::pipeline::process_clip`, `HistoryStore::update_if_unchanged`, `lf_stt::runtime::hub_speech_cached` | Python Hub |
| Dictionary | Add, edit, remove (with Undo) words and replacements | Works | `hub_model::submit_*` → `dictionary.json` | `lf dict`, Hub |
| Dictionary | Import CSV/JSON | Works (file picker, or a typed path when no portal is available) | `DictionaryStore::import_file` | `lf dict import` |
| Snippets | Create, edit, enable, delete with Undo, autosave, external-change reconcile, try-it preview | Works | `HotPhrasesEditor<PhrasesModel>` → `hot_phrases.json` | `lf phrases`, Hub |
| Style | Cleanup level, cleanup on/off, styles on/off, four tones | Works | `hub_model::style_update` → `[cleanup]`, `[llm] cleanup_enabled` | Hub |
| Style | Per-app category detection on Linux | Honest-off (banner: everything uses "Other") | — | — |
| Settings | Every row in `controllers::settings::SPECS` | Works with validation | `apply_config_update`. Shortcuts are normalised and conflict-checked through `lf_core::shortcuts` | `lf config`, Hub |
| Settings | Sounds and meeting detection on Linux | Honest-off | — | — |
| Settings | Data locations, what leaves the device, clear history, read-only current config | Works | — | — |
| Settings | Settings assistant (natural-language change): preview, explicit apply, undo that keeps newer edits, stale-preview and conflict handling | Works (native agent on explicit paths, loopback Ollama; writes through `settings_worker::dispatch`). Sandbox: native agent with a scripted offline chat | `hub_settings`, `settings_agent_native`, `settings_worker` | `lf tweak`, `lf-rs tweak` (the same `lf-agent`, default config/dictionary/undo paths), Hub |
| Settings | Run setup again; sandbox-only simulated runtime state selector | Works | — | — |
| Settings | Launch at login | Works in the default macOS app: a switch over the login agent (`com.cortexrnd.localflow`, which runs `lf-desktop --background`), status read and changes made off the UI thread through the bundled helper. Other macOS builds point to `lf agent`; honest-off on Linux and Windows | `lf_ui::launch_agent::NativeLaunchAgent`, `Contents/Resources/macos_launchagent.sh` | `lf agent install`, `lf-rs agent install/uninstall/status` (`lf-rs agent install` never replaces a native install's agent) |
| Models | Speech engine and model size | Works (`models_layout::set_speech`; MLX refused off Apple silicon) | `[stt]` | `lf stt`, `lf-rs stt list/use`, Hub |
| Models | Speech models on this computer: installed / downloading (progress, cancel) / failed (retry) / in use; download, use, delete with confirmation | Works in `--features runtime` builds (default build explains the rebuild). Delete is refused for the selected model and for models leased by a running LocalFlow, re-checked at delete time; only managed, non-symlinked cache folders are removed | `lf_stt::model_storage`, `stt_lease`, `FlowModelBackend` | `lf setup`, `lf-rs stt download` (Python catalog), Hub |
| Models | Cleanup model: Ollama installed list, or a typed model ID | Works (background list, `cleanup_picker` states) | `[llm] model` | `lf llm`, Hub |
| Models | Provider keys: add or replace (masked, cleared after save), remove (with confirmation), use or activate | Works through `ProviderKeys` and the OS keyring. Key values are never shown or kept. Key presence is read on a worker and cached (render never touches the keyring); save, use, remove and import run on workers too | keyring + `[llm]` | `lf keys`, `lf llm use`, Hub |
| Models | Import keys from the environment or a `.env` file (selection, overwrite marker, counts) | Works. Values never shown or logged; active provider unchanged; providers overridden by `LOCALFLOW_PROVIDER_KEY_<ID>` can't be imported | `keys::detect_imports`, `ProviderKeys::save_imports` | `lf keys import`, Hub |
| Models | Test connection | Works on click only, background, 10 s timeout, model-list probe, no prompt sent, three fixed result sentences. The provider in use is probed as configured (`factory::build_llm` + `healthcheck`, keeping its endpoint and endpoint-bound key); other rows probe their preset with the saved key (`ProviderKeys::test_llm`) | provider HTTP | Hub |
| Ask | Question and answer, examples, time filter, citations to History or vault files, Stop | Works when the service is up. Offline banner and retry otherwise | `HttpAskBackend` → `/api/recall` | `lf recall`, `lf-rs recall` (local `lf_ask`, no service needed), Hub |
| Ask | Source filter | Honest-off (the adapter refuses restricted sets) | — | — |
| Meetings | Feature off: explanation and turn-on button | Works (says a restart is needed) | `[features] meetings` | `lf config` |
| Meetings | Start, notes autosave (800 ms, ordered), stop and save, chat, open saved note, recent notes | Works when the service is up | `HttpMeetingClient` → `/meeting/*`, `hub_model::recent_notes` | `lf meeting`, `lf-rs meeting start/stop/dismiss`, Hub |
| Meetings | Auto-detect on Linux | Honest-off | — | — |
| Prompts | List, filter by status, approve or reject with conflict messages, pending badge | Works when the service is up | `HttpPromptQueue` | `lf prompts`, `lf-rs prompts list/show/approve/reject`, Hub |
| Prompts | Dispatch to Orca | CLI only (the page says so) | — | `lf prompts dispatch`, `lf-rs prompts dispatch` |
| Shell | Sidebar with 10 destinations, light/dark from the system, keyboard map, toasts, confirmation dialogs, minimum window size 960 × 640 | Works | — | — |
| Shell | Narrow layout (below 1100 px): History list or detail with Back | Works (History) | — | — |
| Shell | Single instance and page routing (including Setup) | Works per mode and data folder: OS lock held for the process, `hub_route::RequestFile` hand-off, requests queued behind the overlay or a dialog; if the owner exits mid hand-off the new window consumes and routes the newest request. Own namespace (`~/.localflow/desktop/`, `<sandbox>/desktop-instance/`), so it still runs beside the legacy Hub without routing to it. `--handoff` only hands a request to an open window (exit 3, nothing started, when none is open); `--background` exits 0 without a second window when one is already running. In the default macOS app, closing the window hides the app instead of quitting (Quit still ends it), and a Dock click, `open`, a second launch or a hand-off shows it again | `singleinstance`, `hub_route` | Hub |
| Shell | Screen-reader tree | Not possible with GPUI 0.2.2 (no accessibility API) | — | `lf-hub` on macOS (`LOCALFLOW_UI=legacy bash install.sh`) |
| Dictation | Linux global hotkeys in the Rust engine | Works on X11 (listen-only XInput2 raw events via `x11rb`, no grab or extra permission; hold, toggle, chords, sides, repeat suppression, clean stop). Wayland: explicit "unsupported" with the reason. Listener readiness is published only after the platform accepted it. If the listener dies, held keys count as released: a hold recording ends and is transcribed; a toggle or command recording is discarded | `lf_input::linux` | Python runtime |
| Dictation | Windows global hotkeys in the Rust engine | Listen-only Win32 keyboard hook on the current desktop; supports hold-to-talk, chords, sided modifiers, repeat suppression, and clean stop. Printable shortcuts use virtual keys with US punctuation mappings | `lf_input::listener` | Python runtime |
| Dictation | Tray item | Works on Linux (StatusNotifierItem), Windows and macOS (menu bar item, not shown in `--sandbox`): status, Open, dictation switch, Paste last transcript (this window's engine only; on macOS refused unless, when the window handles the request, the app frontmost when it was chosen is still frontmost and isn't LocalFlow; as with the paste shortcut, focus can change after that check and before the keystroke), Quit. macOS: type-checked in CI and an earlier native probe exercised the status item and menu callbacks; Open, status, the dictation switch, Paste last transcript (shown disabled, with no transcript) and Quit were checked by hand on macOS arm64 (gate 1); pasting itself and the focus check weren't exercised there. In the default macOS app the menu bar item stays while the window is closed (hidden); that has not been run on a Mac | `lf_runtime::menubar::MenuModel`, `tray-icon` / `ksni` | Python runtime |

Wispr Flow features that LocalFlow doesn't plan (account, team sharing, sync, mobile,
cloud storage) have no placeholders in the UI. See `docs/wispr-parity.md`.

## Cutover gates (all required before 4b, the default promotion)

**Status at 4b.** The owner chose to promote the conditional default (4b)
after closing the tray, History retry and accessibility items, with Devin's
review and a simulated GitHub CI run as the acceptance check and native
interactive QA waived. That decision did not mark the gates below met. Gate 1
(interactive parity review) and gate 5 (install, reinstall, uninstall,
permission and Gatekeeper checks) have since been validated by hand on macOS
arm64 on 2026-11-28 (`v0.2.3` evidence archived in git history, at `3e78614`), and
their macOS arm64 portions are met; macOS x86_64 remains CI-only, not
interactively reviewed. The known limits, found items and waivers below still
stand. Gate 8 is met by a reviewed capture of `main` (see gate 8).
Gate 7 is met by the owner's acceptance of keyboard-only support.

**Status at the macOS default-installer change (this PR, v0.2.6).** The
default-installer integration is implemented for macOS while gate 1 is still
open overall and the promoted bundle has not been run on a Mac. This PR does
not mark any gate met. What it verified and what it did not is listed in
[macOS default app: verified and not verified](#macos-default-app-verified-and-not-verified);
the most valuable check before tagging is a hands-on run of the promoted app
with a real microphone on Apple silicon and on Intel. Legacy retirement (step
5) still requires every gate, and Linux/Windows default-installer integration
has not started.

1. **Parity.** Every row marked Missing above that the Python Hub or `lf-hub` offers
   works in `lf-desktop`, or the owner explicitly waives it. PR 2 implemented the
   setup wizard, model storage, the settings assistant, key import, Test LLM, and
   single-instance and page routing; they need interactive review on Linux
   (X11 and Wayland) and macOS before this gate is met. No rows remain marked
   Missing: the tray item (Linux, Windows and macOS) and History retry (runtime
   builds) are implemented and reviewed as below.

   Reviewed interactively on Linux and Windows on 2026-11-24 and on macOS
   arm64 on 2026-11-28. The macOS portion is met on arm64; macOS x86_64
   remains CI-only, not interactively reviewed. Gate 1 as a whole stays open:
   the Weston 9.0.0 start panic below is neither fixed nor accepted, and the
   "Not reviewed" items remain.
   - macOS 26.6.2 (build 25G83, arm64): the `v0.2.3` release archive
     `LocalFlow-Preview-0.2.3-macos-arm64.tar.gz` (matches
     `SHA256SUMS-gpui-preview`; `lf-desktop 0.2.3`), real mode with throwaway
     homes, local stand-ins for providers only (`v0.2.3` evidence screenshots
     and hashes archived in git history, at `3e78614`). All of these worked:
     - Setup: all seven steps and Apply. Seeded unrelated config values,
       `features.meetings = true` among them, were unchanged (13 of 13). The
       host had no input devices: no microphone prompt appeared, the
       microphone test failed, and the trial stayed blocked until a speech
       model existed, without claiming readiness.
     - Model storage, through a loopback Hugging Face proxy (`HF_ENDPOINT`,
       about 250 KiB/s): Whisper Tiny download with progress, Cancel (no
       partial blob, no "0 bytes" card), a full second download (77,691,713
       bytes), Use, a refused delete of the selected model, and a confirmed
       delete.
     - Settings assistant, against a local Ollama stand-in: "turn off
       dictation" previews exactly "Dictation: On → Off", Apply changes only
       that setting, and Undo restores it, byte for byte for the app's
       canonical config. A sparse hand-written config is normalized on Apply,
       so that file can't be restored byte for byte.
     - Key import from a `.env` by typed path (2 fake keys; values never
       shown), and Test connection: no request before the click, then one
       local `GET /models` with an `Authorization` header.
     - Single instance and page routing: second launches to History, Settings
       and an unknown page exit 0 and change or notify the open window; one
       process remains.
     - Menu bar item: Open, status, the dictation switch, Paste last
       transcript (disabled) and Quit.
     - History Retry with native whisper.cpp Tiny, with only the `v0.2.3`
       Python app's faster-whisper Tiny (through `LOCALFLOW_PYTHON`), and with
       neither, where the row is left alone with the combined error. The
       dictation count follows Retry and Delete.
     - Closing from the title bar, three times: exit 0, empty stderr, no
       process left.
     - Follow-up: the Custom OpenAI-compatible provider row still labels
       itself `Your endpoint`; the provider itself works.
   - Linux X11: the `v0.2.3` release package (`lf-desktop 0.2.3`) on Ubuntu
     22.04 with Mesa's software Vulkan driver, in nested X11 (Xephyr, Openbox,
     1280 × 850), real mode with throwaway homes. All of these worked:
     - Setup: all seven steps and Apply on a fresh home. Four unrelated config
       values seeded beforehand, `features.meetings = true` among them, were
       unchanged. With no microphone the trial stays open and says so.
     - Model storage: Whisper Tiny download with progress, cancel, download
       again, Use, a refused delete of the model in use, and a confirmed delete.
       The stored-file card and the Delete dialog name Tiny.
     - Settings assistant, against a local stand-in for the model: "turn off
       dictation" previews "Dictation: On → Off", Apply changes only that key,
       and Undo restores the file byte for byte.
     - Key import from a `.env` by typed path (2 keys; values never shown), and
       Test connection, which sends a request only on click.
     - Single instance and page routing: a second launch exits 0 and the open
       window changes page; an unknown page shows its notice in the open
       window.
     - Tray on a KDE Plasma host: status, Open, the dictation switch, Quit.
     - History Retry with native whisper.cpp weights, with only the Python
       app's faster-whisper model (through the `v0.2.3` Python app), and with
       neither, where the row is left alone with a message. The dictation
       count follows Retry and Delete.
     - Closing from the title bar, three times: exit 0, no panic, no process
       left.
   - Linux Wayland, same package:
     - sway 1.7 (headless): first paint, three page handoffs (the unknown-page
       notice among them) and a keyboard action in setup each repainted
       without a resize. Mouse input wasn't exercised there.
     - Cage 0.1.4 (nested on X11): setup through Apply, the tray's status,
       switch and Quit, and first paint work, but new content appeared only
       after the Cage window was resized, and tray Open didn't restore a
       minimized Cage window.
     - Weston 9.0.0: `lf-desktop` panics on start with `UnsupportedVersion`
       (exit 101).
   - Windows (Server 2022), on packages built from the fixes before the
     release: setup's seven steps and Apply, Models (Whisper Tiny download,
     select, delete) and History Retry through the Python app's model, with
     native weights, and with neither. The `v0.2.3` zip's pages, close and
     second-launch hand-off are under gate 5.
   - Found and not fixed:
     - A second launch with an unknown page while setup is open leaves the
       wizard covering Home and the notice until the wizard is closed.
     - The Weston 9.0.0 start panic above. The owner hasn't accepted it as a
       known limit.
   - Found and fixed since: after a cancelled download, Models kept a
     "0 bytes" stored-file card. The stored-files list now leaves out a model
     folder with no bytes in it (covered by unit tests; confirmed in a window
     on macOS, not re-run on Linux).
   - Not reviewed: macOS x86_64; a real microphone (the trial, dictation); a real
     model for the settings assistant; the native file picker; mouse input
     on Wayland outside Cage; an X11 desktop with a real GPU.

   Known limit, accepted by the owner (Taj, 2026-11-24, answer: "Accept as known
   limit"): on a remote X11 desktop with software rendering, `lf-desktop` can open
   with a title bar and an unpainted (blank) window body. It was seen on
   TigerVNC's X server (Xtigervnc 1.12) with KWin and Mesa's software Vulkan
   driver (llvmpipe), with compositing on or suspended. The same build renders
   under nested X11 (Xephyr), Xvfb and Wayland (Cage), and `vkcube` renders on
   that same desktop. The cause is not pinned down; GPUI picks a 32-bit ARGB
   visual there. An X11 desktop with a real GPU was not tested. This limit does
   not by itself keep gate 1 open.
2. **Data safety.** [`gpui_data_safety.py`](../scripts/gpui_data_safety.py) compares
   the whole real config directory (including `api-token` and `launch/`),
   `~/.localflow` and the keyring by hash before and after a scripted sandbox
   session that writes every sandbox store, and fails if any of those writes did not
   happen. In real mode, every write goes through `config_write`
   or the existing store APIs. The unit tests in `data.rs`, `sandbox.rs` and
   `controllers/*` cover this already.
3. **Platforms.** The app builds and passes tests on Linux (X11; Wayland is not
   exercised) and macOS in CI. Today `gpui.yml` runs fmt, clippy, tests and the
   build for both the default and the `--features runtime` build on Linux, and
   type-checks both on macOS; `gpui-package.yml` builds, verifies and
   smoke-installs the release (runtime) package on Linux x86_64, macOS arm64 and
   macOS x86_64. On macOS and Windows CI only the `lf-desktop` library unit tests
   of the default build run. Launching it on a machine with no GPU shows a clear
   error, not a crash.
4. **Launch integration.** `lf hub --page X` opens `lf-desktop` on page X when
   it's installed and falls back to the current UI otherwise. Two launches hand
   over the page instead of opening two windows. 4a implements this behind the
   opt-in (a hand-off exits 0 and is not treated as a failure); 4b applies it
   by default on Linux and macOS to a set-up Hub / phrases window when a
   candidate is installed, quietly opening the legacy window when nothing is,
   for setup and on first run. On macOS, when the candidate is the owned
   default app (`~/Applications/LocalFlow.app` running `lf-desktop`, see the
   default-installer row), setup and first run open its own wizard, and the
   launch goes first to the running app (`--handoff`, exit 3 when none is
   open), then through `/usr/bin/open -a`. Verified by fake-executable tests only,
   not against a real window. `lf-rs hub` follows the same rules with
   byte-identical notices (`rust/lf/src/desktop_launch.rs`, compared with
   `lf hub` in `tests/test_rust_parity.py`).
5. **Packaging.** The installers ship a release `lf-desktop` and its system-library
   requirements are documented per distribution. The `rust/` workspace CI matrix
   isn't weakened. PR 3 ships it as a separate preview package and installer.

   Since the default-installer change (v0.2.6), on macOS the default
   `install.sh` ships it: the release's `LocalFlow-<ver>-macos-arm64.tar.gz`
   and `-x86_64.tar.gz` hold `LocalFlow.app` (`com.cortexrnd.localflow.app`,
   `LocalFlowRuntime=rust`, the login-agent helper in `Contents/Resources`),
   listed in the release's one `SHA256SUMS`; the macOS Preview package is no
   longer built. Checked by fixture tests on Linux
   (`tests/test_gpui_packaging.py`, `tests/test_rust_packaging.py`) and by the
   macOS `gpui-package.yml` legs, which build, verify and re-verify the
   archive and run the real `install.sh` with it in a temporary HOME without
   `launchctl` or a launch. None of the hand checks below were repeated for
   this bundle; they describe the `v0.2.3` preview packages. Linux and
   Windows still ship only the preview package.

   Checked by hand on Linux x86_64 on 2026-11-24: Ubuntu, X11 under Xvfb, the
   `gpui-preview-linux-x86_64` CI artifact built from `main` at `c74fc9d` (which
   includes #108's generic-CPU whisper.cpp build), installed with
   `scripts/install_gpui_preview.sh --archive … --sha256 …` into a fresh HOME
   that already had `~/.localflow` and `config.toml`.
   - Install creates only the three documented paths:
     `~/.local/share/localflow-preview/`, the `~/.local/bin/localflow-preview`
     link and `localflow-preview.desktop`. The desktop entry passes
     `desktop-file-validate`.
   - The installed files are owned by the user. No file is setuid, setgid or
     world-writable. `ldd` resolves every library and finds Sherpa-ONNX and ONNX
     Runtime inside the package.
   - The install step opens the window on Home. The desktop entry's `Exec` opens
     it too, and with `--page History` it opens on History. Both close with
     Ctrl+Q.
   - Installing again over the existing copy works. A wrong checksum is refused,
     and so is a foreign file at an owned path. Nothing changes in either case.
   - Uninstall removes the three paths. After a `--no-launch` install and after
     its uninstall, every file under `~/.localflow` and `~/.config` has the same
     SHA-256 as before. Opening the app is not covered by that comparison: the
     launched window left `config.toml` as it was but wrote
     `~/.localflow/desktop/main-app.lock` and, in a home without one,
     `~/.localflow/history.sqlite`. Uninstall leaves both in place.

   Checked against the published release on 2026-11-24. `v0.2.3` (tag at
   `eb8b88a`) is the first release that carries the preview package, as the
   owner decided (Taj, 2026-11-24, "Tag next release").
   - The release has the four archives (`linux-x86_64`, `macos-arm64`,
     `macos-x86_64`, `windows-x86_64`) and `SHA256SUMS-gpui-preview`, and every
     archive matches its line in that file.
   - On Linux x86_64 (Ubuntu, X11 under Xvfb), in a fresh HOME that already had
     `~/.localflow` and `config.toml`, the tag's
     `scripts/install_gpui_preview.sh` run with no arguments downloaded
     `v0.2.3`, verified it and installed 0.2.3 over a 0.2.2 CI package: a real
     version-to-version upgrade. The installed `lf-desktop` has the same
     SHA-256 as the one in the release archive. The window opened on Home and
     closed with Ctrl+Q.
   - With no display, the same no-argument run installs without opening the
     app. After it and after its uninstall, every file under `~/.localflow`
     and `~/.config` has the same SHA-256 as before. Opening the window changed
     two header fields of an existing `history.sqlite` (SQLite's file change
     counter and version-valid-for number); its dump is identical.
   - `--release v0.2.2` is refused with "Release v0.2.2 has no
     SHA256SUMS-gpui-preview" and leaves the installed 0.2.3 in place. A copy
     of the installer from before `v0.2.3` stays pinned to `v0.2.2` and needs
     `--release v0.2.3`.
   - The default download on macOS is checked below.

   Checked by hand on Windows on 2026-11-24: Windows Server 2022 (build 20348),
   `LocalFlow-Preview-0.2.3-windows-x86_64.zip` from the `v0.2.3` release,
   downloaded in Chrome and extracted with Explorer.
   - The download matches `SHA256SUMS-gpui-preview`. The folder holds
     `lf-desktop.exe`, four DLLs, `README.txt` and `MANIFEST.json`.
   - `lf-desktop.exe` is unsigned. The first double-click stops at SmartScreen's
     "Windows protected your PC"; **More info**, then **Run anyway** (publisher
     "Unknown publisher") starts it, as `README.txt` warns. The second launch
     didn't prompt.
   - It opens with no console window, on setup's Quick checkup in a profile
     with no LocalFlow config. Home, History, Settings and Models & keys open.
     The title-bar X leaves no process, tray icon or crash event.
     `lf-desktop.exe --version` prints `lf-desktop 0.2.3`.
   - A second double-click while the window is open brings that window forward
     on Home, still as one process.
   - Deleting the folder removes the app. Nothing was added to the Start Menu,
     Desktop, Startup, the Run keys, `%LOCALAPPDATA%` or `%APPDATA%`. The app
     wrote only `history.sqlite` (no rows) and two lock files in `desktop\`
     under `%USERPROFILE%\.localflow`, which stay.
   - Not checked: setup's Apply, model downloads, dictation, and other Windows
     versions or SmartScreen policies.

   Checked by hand on macOS on 2026-11-28: macOS 26.6.2 (build 25G83, arm64),
   throwaway homes (`v0.2.3` evidence archived in git history, at `3e78614`).
   - The `v0.2.3` tag's `scripts/install_gpui_preview.sh`, run with no
     arguments in a fresh HOME, downloaded `v0.2.3`'s macOS arm64 archive
     (SHA-256 `3bf4a337…02ec`, matching `SHA256SUMS-gpui-preview`), verified
     it, installed `$HOME/Applications/LocalFlow Preview.app` and opened it on
     setup's Quick checkup.
   - The bundle is `com.cortexrnd.localflow.desktop-preview`, executable
     `lf-desktop`, version 0.2.3. `codesign --verify --deep --strict` passes
     (ad-hoc signature); `spctl -a -vv` rejects it (not notarized). `otool`
     shows system frameworks plus the bundled `@rpath` Sherpa-ONNX and ONNX
     Runtime libraries.
   - The installed files are owned by the user, with no setuid, setgid or
     world-writable files, links or special files. Only the app path is
     created; sentinel files under `.config` and `.localflow` were unchanged.
     Opening the app wrote only `.localflow/desktop/main-app.lock` and
     `.localflow/history.sqlite`.
   - Installing again over the existing copy works. A wrong checksum is
     refused, and so is a foreign file at the app path. Nothing changes in
     either case.
   - Uninstall removes only the app path. `.config` and `.localflow` hashes
     are identical before and after.
   - Gatekeeper, with a quarantine attribute applied: opening shows
     "LocalFlow Preview Not Opened" ("Apple could not verify …"). Privacy &
     Security shows "LocalFlow Preview was blocked to protect your Mac";
     Open Anyway asks for administrator authentication, then launches it.
   - Permissions on the Quick checkup, on a host with no input devices:
     microphone permission and Accessibility unknown, Input Monitoring not
     granted. The app offers Open Settings and Check microphone and doesn't
     claim dictation is ready.
   - Not checked: a version-to-version upgrade on macOS (`v0.2.3` is the
     first release with the package, so only a same-version reinstall), a
     real microphone, notarization, and macOS x86_64.

   The macOS portion is met on arm64; macOS x86_64 remains CI-only, not
   interactively reviewed.

   Waived by the owner for the launcher switch (Taj, 2026-11-24, "Waive for
   launcher"): at the time the default installers (`install.sh`, `install.ps1`)
   didn't ship the preview and needed not for this gate, because the launcher
   falls back to the legacy window when no preview is installed. On Linux and
   Windows that still holds; on macOS `install.sh` now ships the app (above).
6. **Honest runtime status.** Home and the sidebar report listening, input device
   and warnings from a runtime signal (PR 2: status-file protocol 2 from the Rust
   runtime). HTTP reachability alone is never shown as dictation readiness. Before
   cutover the Python runtime either writes protocol 2 or stays labelled
   "status limited".
7. **Accessibility.** Either GPUI exposes an accessibility tree and it's wired up,
   or the owner accepts keyboard-only support and `lf-hub` stays the recommended
   macOS app for screen-reader users. Taj accepted keyboard-only support for
   `lf-desktop`; the macOS screen-reader recommendation is unchanged. Since the
   default-installer change `lf-hub` is opt-in: screen-reader users install it
   with `LOCALFLOW_UI=legacy bash install.sh`, which builds it on their Mac and
   so needs Command Line Tools, Rust and CMake (the installer provisions them,
   as before). A default macOS install no longer gives screen-reader users a
   usable app.
8. **UI verification.** Light and dark screenshots of every page at 1280 × 850 and
   at 960 × 640 are captured from the sandbox with
   [`gpui_screenshots.py`](../scripts/gpui_screenshots.py) and reviewed.
   **Met** (2026-11-25): all 44 PNGs captured from `main` at `2f74708` (with
   #148 and #152) by the command below and each one looked at. No text, control
   or theme is cut off, overlapped or unreadable at either size or in either
   theme; the Home Recent row ends in an ellipsis at 960 wide (#152).
   - Noted, not blocking: at 960 wide the Settings tab row wraps "Advanced"
     onto a second line; the Prompts subtitle shows literal backticks around
     `lf prompts dispatch`; the capture machine had no Japanese font, so one
     History fixture row shows empty boxes.
   - Not covered: each page is captured in its opening state only, so Setup
     steps 2 to 7, Meetings turned on, the other tabs of Settings and Models,
     and anything below the fold are in no capture.

### Run gates 2 and 8 on Linux

The Linux job in [GPUI desktop CI](../.github/workflows/gpui.yml) runs both
scripts and uploads `gpui-data-safety` and `gpui-screenshots`. CI uses an
isolated home with populated fixture stores; the local Gate 2 command below
uses your existing stores.

Build `lf-desktop` with the [GPUI build dependencies](../.github/workflows/gpui.yml).
The capture scripts use Xvfb, Openbox, ImageMagick, and the Linux Secret Service
and appearance portal. On Ubuntu/Debian, install `xvfb xauth x11-utils xdotool
openbox imagemagick dbus-x11 python3-dbus python3-gi mesa-vulkan-drivers` in addition
to the build dependencies. Use the system Python (3.10+) for the D-Bus bindings.

```bash
cargo build --manifest-path rust/lf-desktop/Cargo.toml --locked --bin lf-desktop
binary="$PWD/rust/lf-desktop/target/debug/lf-desktop"

# Gate 2: keep the current HOME, config overrides and D-Bus session.
xvfb-run -a -s '-screen 0 1600x1000x24 -dpi 96' /usr/bin/python3 \
  scripts/gpui_data_safety.py "$binary" artifacts/gpui-data-safety

# Gate 8: the private bus provides deterministic light/dark preferences.
# Disable Composite so the GPUI client pixels are capturable under Xvfb.
dbus-run-session -- xvfb-run -a -s '-screen 0 1600x1000x24 -dpi 96 -extension Composite' /usr/bin/python3 \
  scripts/gpui_screenshots.py "$binary" artifacts/gpui-screenshots
```

Use new artifact directories each run. Gate 2 requires a persistent GNOME
Keyring default collection in the current session; it fails unless the `default`
alias resolves to a collection whose `<name>.keyring` file is in the monitored
keyrings directory used by the running daemon, and it refuses to run while a legacy
`~/.gnome2/keyrings` directory exists. Run it with LocalFlow and other
writers to the monitored stores stopped. It adds a word to the **sandbox**
Dictionary with the keyboard in the window, then runs `lf-desktop --sandbox
--sandbox-exercise`. That makes one write through the page controllers to each other
sandbox store (a Settings change, a provider key saved to the in-memory keyring, a Hot
Phrase, a History delete and approving a pending Prompt) and reads each one back. It is
refused while that sandbox is open in a window. The script
also checks the file-backed sandbox stores itself, and fails if any write is missing.
It then checks that the whole real config directory (`config.toml`, `api-token`,
`launch/` and any other file), `LOCALFLOW_CONFIG` and the legacy config,
`~/.localflow`, and the GNOME Keyring backing files did not change. `lf-desktop`
never creates or rotates the API token, so no token write is scripted. `before.json`
and `after.json` contain only per-store HMAC-SHA256 digests with a per-run key;
compare them only within the same run. Other keyring backends are not supported by
this script. Gate 8 writes 44 PNGs (10 pages and Setup × two themes × two sizes).
It launches `lf-desktop` with `GPUI_X11_SCALE_FACTOR=1` (which GPUI reads before
`Xft.dpi` and RandR) and fails if the process did not get it, so host HiDPI
settings cannot change the captured layout. It also fails if `lf-desktop`
reports a page name it does not know (it would show Home instead) or if two
captures have identical pixels, and it writes `manifest.json` with each PNG's
page, theme, size and ImageMagick pixel signature.
Review the PNGs for legibility and layout at both sizes; capture success alone
does not complete the review.

## macOS default app: verified and not verified

The default-installer change (v0.2.6) was written and tested on Linux. Nothing
in it was built, installed or opened on a Mac by hand.

**Verified**, with the evidence:

- The owner rule, autostart and close decisions, `--background` / `--handoff`
  argument rules, the hand-off without a window (`handoff_only`), login sync
  and the Settings copy: `lf-desktop` unit tests; `--handoff` exiting 3 in an
  empty HOME without opening a window: `rust/lf-desktop/tests/cli.rs`.
  `lf_ui::launch_agent::bundled_helper` accepting `lf-desktop` only with the
  helper file: `rust/lf-ui/src/launch_agent.rs` tests.
- The bundle layout, `Info.plist`, helper copy and signing identifier written
  by the builder, the verifier's checks, `scripts/mac_app_assets.sh`'s
  refusals and the release job's wiring and uploaded set under stubs:
  `tests/test_gpui_packaging.py`, on Linux with fake `plutil`/`codesign`.
- The login-agent helper with `lf-desktop` (`ProgramArguments`, stopping both
  executables, `stop-app`, `restore-python`): `tests/test_rust_packaging.py`
  with fake `launchctl`.
- Launcher discovery and ownership of the main bundle, the legacy Preview
  fallback, setup/first-run routing and the `--handoff` then `open -a`
  sequence: `tests/test_desktop_launch.py` with fake executables, `lf` Rust
  tests and Python/Rust parity (`tests/test_rust_parity.py`); native-app and
  agent detection: `tests/test_audit_packaging.py`, `tests/test_appbundle.py`
  and `rust/lf/src/native.rs` tests.

**To be checked by CI (not yet run on this tree):**

- On macOS runners only: the `gpui-package.yml` macOS legs will build, verify
  and re-verify the archive and run the real `install.sh` with it in a
  temporary HOME (upgrade over a seeded `lf-hub`, backup, `--rollback` both
  ways, reinstall, `--uninstall`), with `LOCALFLOW_SKIP_LAUNCHCTL=1` and
  `--no-launch`. No CI run has built the promoted `LocalFlow.app` yet; the
  result of the first one is not recorded here.

**Not verified:**

1. **The promoted app has never been run.** Hidden start (`--background`),
   hide on close, reopen, the menu bar item while hidden, autostart timing and
   the `--handoff` + `open -a` sequence come from reading GPUI's source and are
   covered only by pure-logic tests. No interactive macOS run of the promoted
   bundle was done.
2. **Dictation with a real microphone in `lf-desktop` on macOS has never been
   tested** (already recorded under gate 1). This change makes that app the
   one that dictates for every new Mac user. A hands-on check on Apple silicon
   and Intel before tagging is the single most valuable gate.
3. **macOS x86_64 will be built only in CI.** No promoted `LocalFlow.app`
   has been built for it yet (only the old Preview bundle was); its CI leg
   will be the only build, verification and smoke install.
4. **No version-to-version upgrade on a Mac**, including the `lf-hub` →
   `lf-desktop` cutover of an existing install, the backup and `--rollback`
   with a real `launchctl`.
5. **Permissions.** Expected, untested: Microphone, Accessibility and Input
   Monitoring are asked for again at the cutover and at every upgrade (the
   ad-hoc signature changes), and stale entries may need removing by hand
   under Privacy & Security. Which process macOS attributes the request to
   when the app is started by launchd, by Finder or by `open` is unverified.
6. **Not notarized.** The app is ad-hoc signed only (no Developer ID, no
   notarization); its signature carries no identity, and `SHA256SUMS` comes
   from the same release as the archive, so the download check proves
   integrity against the release, not who published it.
7. **macOS 13 floor.** The app needs macOS 13.0 or later, or higher if a
   bundled library needs it (`LSMinimumSystemVersion` is computed at build time
   and no promoted bundle's value has been recorded yet; `install.sh` checks
   the real value before replacing anything). On older Macs the
   alternatives are `LOCALFLOW_UI=legacy` (`lf-hub`, built on the Mac; its own
   minimum macOS version has not been verified) or
   `LOCALFLOW_RUNTIME=python`.
8. **Accessibility regression by default.** `lf-desktop` has no screen-reader
   support; `lf-hub` is now opt-in (gate 7) and needs developer tools to build.
9. **Feature parity.** Gate 1 is open overall; anything `lf-hub` does that
   `lf-desktop` does not (for example its menu-bar meeting status) is lost by
   default. Not audited for this change.
10. **Release pipeline.** The new `release` job, draft-then-publish and the
    six-entry `SHA256SUMS` are fixture-tested only and first run for real on
    the tag; run **Mac installer** with `workflow_dispatch` first
    ([`docs/releasing.md`](releasing.md)).
11. **Between merge and tag** the README one-liner points at a tag that
    doesn't exist yet and fails (404). Download links outside this repository
    that point at an older release keep installing `lf-hub` until they are
    changed.
12. **Base-system tools.** The default path assumes `curl`, `tar`, `shasum`,
    `plutil`, `codesign`, `sw_vers` and `sysctl` exist on a Mac without
    Command Line Tools. Believed true; not checked on a clean machine.
13. **First start before permissions exist.** Autostart may fail once with a
    microphone or input warning; the user then presses Start on Home. The exact
    experience is unverified.
14. **Lock behaviour with another runtime.** When another LocalFlow runtime
    already dictates, the embedded server starts and is shut down again before
    "owned elsewhere" is reported, as in `lf-hub`. `lf-desktop` keeps its own
    window lock (`~/.localflow/desktop/main-app.lock`), separate from
    `lf-hub`'s.
15. **Two menu bar items** are possible if a Python runtime's menu bar runs
    beside `lf-desktop`, which doesn't take the `menubar` lock `lf-hub` takes.
16. **Local verification limits.** The Linux machine this was written on can't
    run `codesign`, `launchctl` or `hdiutil` for real.

## Architecture notes for contributors

| Path | Contents |
|---|---|
| `src/data.rs` | `DataRoot` (explicit paths for every store) and `Services`. Nothing calls a default-path store constructor |
| `src/remote.rs` | `Remote::Http`, which uses the configured host and port and the token from the explicit token path, or `Remote::Sandbox` (fakes). All calls block, so they run on GPUI's background executor and results come back with a generation check |
| `src/controllers/` | Portable page logic with no GPUI types. Tested with `cargo test` and no display needed |
| `src/ui/` | The only styling layer: tokens (`theme.rs`), buttons, switches, segmented controls, selects, text input and banners. A test fails if a colour literal appears outside `theme.rs` |
| `src/pages/` | One module per destination, built only from `ui/`; `pages/setup.rs` is the setup overlay |
| `src/launch.rs`, `controllers/instance.rs` | Window lock first, then sandbox prepare/reset; page hand-off |
| `controllers/capabilities.rs` | The launch facts (sandbox, runtime feature, `--engine`, and `owner`: the default macOS app per `owns_dictation`) that decide what may run, plus the autostart and close decisions |
| `controllers/runtime_state.rs`, `controllers/engine.rs` | Runtime observation → truthful status; the opt-in engine owner thread |
| `controllers/setup_flow.rs`, `jobs.rs`, `model_storage.rs`, `key_import.rs`, `assistant.rs` | Wizard state machine, shared download registry, model storage, key import / preset Test connection, settings assistant |
| `controllers/provider_ops.rs` | Models-page adapter over the existing provider APIs (no new shared API): import sessions, the one-mutation gate, editor lifetimes, Test connection targets (configured vs preset), sandbox Ollama listing and `.env` fixture |
| `rust/lf-input/src/linux.rs` | X11 raw-key source and the platform-independent translation/pump it feeds the hub with |
| `rust/lf-runtime/src/status.rs` | Status-file protocol 2 (`StatusReporter`, `StatusFile`) |
