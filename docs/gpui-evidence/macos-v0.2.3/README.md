# macOS evidence for gates 1 and 5 (`v0.2.3` preview)

Evidence for the macOS portions of gates 1 and 5 in
[`docs/gpui-migration.md`](../../gpui-migration.md#cutover-gates-all-required-before-4b-the-default-promotion).

- Date: 2026-11-28.
- Host: macOS 26.6.2 (build 25G83), arm64.
- Archive: `LocalFlow-Preview-0.2.3-macos-arm64.tar.gz` from the published
  `v0.2.3` release, SHA-256
  `3bf4a337b90d755a29e3fbe5183bf60b6af9adec0c589a1d52a20b8c312e02ec`, which
  matches its line in `SHA256SUMS-gpui-preview`.
- Binary: `lf-desktop 0.2.3`, SHA-256
  `6d7297743d923b73b27b08c02dd6900cf36e3eda3f2f4d2c14f6a6ccab80ac44`.

Method: the app ran in real mode (not `--sandbox`) in throwaway HOME
directories. Providers and the settings-assistant model were local stand-ins
(a local Ollama stand-in and a local `/models` stub); no real provider
endpoint or real key was used. The speech model was downloaded from Hugging
Face through a loopback throttling proxy (`HF_ENDPOINT`). Screenshots are
cropped to the relevant window or dialog to keep the repository small.

## Gate 1: parity

- Setup: all seven steps and Apply. Seeded unrelated config values,
  `features.meetings = true` among them, were unchanged (13 of 13 checked).
  The host had no input devices: microphone permission was unknown, no
  microphone prompt appeared, the microphone test failed, and the trial stayed
  blocked until a speech model existed. No readiness was claimed.
- Model storage, through a loopback Hugging Face proxy (`HF_ENDPOINT`) at about
  250 KiB/s so a download could be cancelled by hand: Whisper Tiny showed
  progress (`Downloading · 1 of 77 MB`), Cancel stopped it and left no partial
  blob or "0 bytes" stored-file card, a second download completed all
  77,691,713 bytes, Use selected Tiny, deleting the selected model was refused
  until another was selected, and a confirmed delete worked.
- Settings assistant, against a local Ollama stand-in: "turn off dictation"
  previewed exactly `Dictation: On → Off`, Apply changed only that setting,
  and Undo restored it. Undo is byte for byte for the app's canonical
  serialized config; a sparse hand-written config is normalized (defaults
  written out) on Apply, so that sparse file can't be restored byte for byte.
- Key import from a `.env` by typed path: exactly two fake keys found, values
  never shown, both imported; the fake keychain entries were removed
  afterwards.
- Test connection: no request before the click, exactly one local
  `GET /models` after it, with an `Authorization` header; success shown.
- Single instance and page routing: second launches to History and Settings
  exited 0 and changed the open window's page; an unknown page exited 0 and
  showed its notice in the open window; one process remained.
- Menu bar item: Open, status, the Dictation On/Off switch, Paste last
  transcript (disabled) and Quit worked.
- History Retry, with a locally generated spoken WAV and a seeded history row,
  in three configurations: native whisper.cpp Tiny; only the `v0.2.3` Python
  app's faster-whisper Tiny (through `LOCALFLOW_PYTHON`); and neither. The
  first two updated the same row to "This is a release validation test of
  local flow history retry." (words 4 → 11). With neither, the row was left
  unchanged and the combined error was shown. The dictation count followed
  Retry and Delete.
- Closing from the title bar, three times: exit 0, empty stderr, no process
  left.
- Follow-up (not fixed): the Custom OpenAI-compatible provider row label still
  reads `Your endpoint`. Activation, persistence, the tooltip, bearer auth and
  Test connection are correct.

![Setup wizard's review step before Apply](gate1-setup-review.png)

![Models page downloading Whisper Tiny, showing "Downloading · 1 of 77 MB"](gate1-model-download-progress.png)

![Models page after cancel and re-download: stored Tiny model, no "0 bytes" card](gate1-model-stored-no-zero-card.png)

![Settings assistant previewing "Dictation: On → Off" before Apply](gate1-assistant-preview.png)

![Key import from a .env file listing two keys without showing their values](gate1-key-import-no-values.png)

![Test connection succeeding against the local /models stub](gate1-provider-test-success.png)

![Unknown-page notice shown in the existing window after a second launch](gate1-routing-unknown-page.png)

![Menu bar item open: status, Open, dictation switch, disabled Paste last transcript, Quit](gate1-tray-menu.png)

![History row after Retry with native whisper.cpp Tiny](gate1-history-retry-native.png)

![History row after Retry through the Python app's faster-whisper Tiny](gate1-history-retry-python.png)

![History Retry with no model installed: row unchanged, combined error shown](gate1-history-retry-no-model.png)

## Gate 5: packaging

- Default install: the `v0.2.3` tag's `scripts/install_gpui_preview.sh`, run
  with no arguments in a fresh HOME, defaulted to `v0.2.3`, downloaded the
  macOS arm64 archive, verified its SHA-256, installed
  `$HOME/Applications/LocalFlow Preview.app` and opened it on setup's Quick
  checkup.
- Bundle: identifier `com.cortexrnd.localflow.desktop-preview`, executable
  `lf-desktop`, version 0.2.3. `codesign --verify --deep --strict` passed
  (ad-hoc signature); `spctl -a -vv` rejected it (not notarized). `otool`
  showed system frameworks plus the bundled `@rpath` Sherpa-ONNX and ONNX
  Runtime libraries, and the executable ran.
- Files: owned by the user; no setuid, setgid or world-writable files; no
  links or special files. Only `$HOME/Applications/LocalFlow Preview.app` was
  created. Sentinel files under `.config` and `.localflow` were unchanged.
  Opening the app wrote only `.localflow/desktop/main-app.lock` and
  `.localflow/history.sqlite`.
- Reinstall over the existing install worked. A wrong checksum was refused
  and the installed app's hash was unchanged. A foreign file at the app path
  was refused and left unchanged.
- Uninstall removed only the app path; `.config` and `.localflow` hashes were
  identical before and after.
- Gatekeeper, with a quarantine attribute applied: opening the app showed
  "LocalFlow Preview Not Opened" ("Apple could not verify …", Move to Trash /
  Done). Privacy & Security showed "LocalFlow Preview was blocked to protect
  your Mac" with Open Anyway, which asked for administrator authentication and
  then launched the app.
- Permissions, on the installer-launched Quick checkup: no input devices,
  microphone permission unknown, Accessibility unknown, Input Monitoring not
  granted. The app offered Open Settings and Check microphone and did not
  claim dictation was ready.
- Not checked: a version-to-version upgrade (`v0.2.3` is the first release
  with a macOS preview package, so only a same-version reinstall was run), a
  real microphone, notarization, and macOS x86_64.

![Installer-launched Quick checkup reporting microphone, Accessibility and Input Monitoring status](gate5-installer-open-permissions.png)

![Gatekeeper dialog "LocalFlow Preview Not Opened" for the quarantined ad-hoc app](gate5-gatekeeper-blocked.png)

![Privacy & Security showing "LocalFlow Preview was blocked to protect your Mac" with Open Anyway](gate5-gatekeeper-open-anyway.png)
