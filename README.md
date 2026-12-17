# localflow

Local push-to-talk dictation for macOS, Linux, and Windows. Fully offline speech-to-text using Whisper (`whisper.cpp`) or Parakeet (`sherpa-onnx`) with optional local or OpenAI-compatible LLM cleanup, built in pure Rust with a native GPUI desktop app (`lf-desktop`).

See the [Wispr Flow feature parity comparison](docs/wispr-parity.md) for a feature-by-feature overview.

Release maintainers: [v0.2.7 asset build and publishing](docs/releasing.md).

## What it is

An open-source WisprFlow-style dictation app:
- **Hold left Option** (default) to record — release to transcribe and paste; combo hotkeys toggle instead
- **Offline transcription** via `whisper.cpp` or `parakeet-onnx` (no cloud calls)
- **Optional cleanup** with Ollama or an OpenAI-compatible provider (fix punctuation, casing, remove filler words)
- **Instant paste** into the frontmost app
- **Local history and recall**: search past dictations, ask questions across them and your meetings, and let agents search them through the native [MCP server](docs/recall-and-mcp.md#mcp-server-for-agents)
- **Local HTTP API**: token-authenticated REST server for transcription, meetings, recall, configuration, and headless agents (`/api/agents/*`)

## Documentation

- [Installation, upgrades, permissions, and autostart](docs/installation.md)
- [Models and transcript cleanup](docs/models.md)
- [Dictation, shortcuts, vocabulary, and history](docs/dictation.md)
- [Meetings, notes, speaker labels, and work prompts](docs/meetings.md)
- [Recall and MCP server for agents](docs/recall-and-mcp.md)
- [Configuration reference](docs/configuration.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Granola feature parity](docs/granola-parity.md)
- [Rust runtime](rust/README.md) and [native desktop app](rust/lf-desktop/README.md)

## Easiest install (no Terminal needed)

**macOS:** download `LocalFlow-Installer.dmg` from the
[latest release](https://github.com/CortexRND/localflow/releases/latest) (or from
the artifacts of a "Mac installer" run on the Actions tab).

The DMG is unsigned and not notarized. On macOS 15 and later it may show a dialog saying it "is damaged and can't be opened". Click **Cancel**, not **Move to Trash**, then either use the verified one-line Terminal install under [macOS and Linux](#macos-and-linux) (recommended; it does not need the DMG), or remove the download quarantine:

```sh
xattr -d com.apple.quarantine ~/Downloads/LocalFlow-Installer.dmg
```

Then open the DMG again and double-click **Install LocalFlow**. See the [installation guide](docs/installation.md) for rollback, permissions, autostart, uninstall, and troubleshooting details.

**Windows:** download `Install LocalFlow.cmd` from the same release (or the Actions artifact) and double-click it.

## Getting started (launcher)

LocalFlow's native GPUI setup wizard checks your machine, helps select and download speech and cleanup models, and configures your microphone and hotkey. Audio and speech recognition stay local.

### Platform support

| Platform | Dictation, paste, autostart, notifications | Meetings |
| --- | --- | --- |
| macOS | Full support (`LocalFlow.app`) | Supported |
| Linux | Front-end launcher by default (pass `--engine` and click **Start here** for local dictation; X11 global shortcuts, Wayland paste via `wtype`) | Disabled |
| Windows | Front-end launcher by default (pass `--engine` and click **Start here** for local dictation; `lf-desktop.exe`) | Disabled |

### macOS and Linux

Download the installer for the pinned release, check its SHA-256, then run it:

```sh
curl -fsSLO https://raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.sh && echo "4d2282c365abbf411eae1e99e7dcc2c8fdd9dd347aa66c093afc6dcb1ced71b2  install.sh" | sh -c 'if command -v sha256sum >/dev/null 2>&1; then sha256sum -c -; else shasum -a 256 -c -; fi' && bash install.sh
```

To skip the optional Ollama cleanup-model install, use the `--no-ollama` variant:

```sh
curl -fsSLO https://raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.sh && echo "4d2282c365abbf411eae1e99e7dcc2c8fdd9dd347aa66c093afc6dcb1ced71b2  install.sh" | sh -c 'if command -v sha256sum >/dev/null 2>&1; then sha256sum -c -; else shasum -a 256 -c -; fi' && bash install.sh --no-ollama
```

The installer is pinned to release `v0.2.7`. It verifies the release archives against the release's `SHA256SUMS` / `SHA256SUMS-gpui-preview` before unpacking, and bundles `lf-desktop`, `lf`, and `localflow-mcp`. See the [installation guide](docs/installation.md#macos-and-linux) for the full verification, checkout, rollback, and override behavior.

### Windows

Download the installer for the pinned release, check its SHA-256, then run it:

```powershell
Invoke-WebRequest -UseBasicParsing https://raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.ps1 -OutFile install.ps1; if ((Get-FileHash install.ps1 -Algorithm SHA256).Hash -eq '66B7AD47DE390D16F95A06209C023F6D12BBA0DEF02C688E8F8A23F39B94F85A') { powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 } else { Write-Error 'install.ps1 checksum mismatch; not running it' }
```

The installer downloads `LocalFlow-Preview-0.2.7-windows-x86_64.zip` from the `v0.2.7` release, verifies it against `SHA256SUMS-gpui-preview` and its `MANIFEST.json`, installs `lf-desktop.exe`, `lf.exe`, and `localflow-mcp.exe` into `%LOCALAPPDATA%\Programs\LocalFlow`, adds it to your user `PATH`, and creates the Start Menu shortcut. See the [installation guide](docs/installation.md#windows) for Ollama, offline archive, and uninstall details.

After installation, reopen setup or the Hub at any time:

```bash
lf hub --page setup
```

## Usage

### Desktop app (local dictation)

Open **LocalFlow** from Applications / Start Menu / your application launcher, or from a terminal:

```bash
lf hub
```

- **Hold left Option**, speak, release — transcript pastes into your frontmost app
- Customize shortcuts, models, dictionary, hot phrases, and styles in the app or via `lf config`

Continue with [models](docs/models.md), [dictation](docs/dictation.md), [meetings](docs/meetings.md), [recall and MCP](docs/recall-and-mcp.md), [configuration](docs/configuration.md), and [troubleshooting](docs/troubleshooting.md).

## Architecture

LocalFlow is a pure-Rust codebase (`rust/`):

- **`rust/lf-desktop/`**: Native GPUI desktop app (`lf-desktop`) — setup wizard, Home, History, Dictionary, Snippets, Style, Ask, Meetings, Prompts, Agents, Models & keys, Settings, menu bar / system tray, and embedded dictation runtime
- **`rust/lf-core/`**: Config (v2 TOML + legacy `~/.localflow.toml` migration), API token, OS keyring secrets, dictionary, SQLite history, hot phrases, spoken symbols/punctuation, and styles
- **`rust/lf-audio/`**: Microphone recorder (`cpal`), RMS level meter, and silence/minimum-clip gates
- **`rust/lf-stt/`**: Offline speech-to-text (`whisper.cpp` via `whisper-rs` and Parakeet TDT v2 via `sherpa-onnx`), Hugging Face cache downloads, leases, and lazy engine slot
- **`rust/lf-providers/`**: Ollama and OpenAI-compatible LLM clients, provider presets, and endpoint-bound API keys
- **`rust/lf-input/`**: Global hotkeys (macOS `CGEventTap`, Linux X11 XInput2, Windows low-level keyboard hook) and paste/clipboard injection
- **`rust/lf-runtime/`**: Event-driven dictation state machine, worker loop, live config reload, single-instance lock, and menu bar model
- **`rust/lf-meetings/` & `rust/lf-meetings-backend/`**: Meeting watcher, capture (including macOS ScreenCaptureKit), chunked transcription, templates, summarization, transcript chat, and Orca work-prompt dispatch
- **`rust/lf-diarize/`**: Optional offline speaker diarization and opt-in voiceprints (`sherpa-onnx`)
- **`rust/lf-ask/`**: Local BM25 retrieval across history, transcripts, and meeting notes
- **`rust/lf-agent/`**: Local Ollama settings assistant (`lf tweak` and Settings UI)
- **`rust/lf-agents/`**: Native headless agent launcher and `/api/agents/*` backend
- **`rust/lf-server/`**: Token-authenticated Axum HTTP API server
- **`rust/lf-ui/`**: Headless UI state models, setup/settings controllers, and login-agent integration
- **`rust/lf/`**: Native CLI (`lf` / `lf-rs`)
- **`rust/localflow-mcp/`**: Read-only stdio MCP server for coding agents

## License

LocalFlow is licensed under the MIT License; see [LICENSE](LICENSE).
Third-party Rust crates and bundled native libraries retain their own licenses.
