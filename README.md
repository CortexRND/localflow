# localflow

Local push-to-talk dictation for macOS, with best-effort Linux and Windows support. Fully offline STT using Whisper or Parakeet, optional LLM cleanup, and phone access via Tailscale.

See the [Wispr Flow feature parity comparison](docs/wispr-parity.md) for a feature-by-feature overview.

Release maintainers: [v0.2.7 asset build and publishing](docs/releasing.md).

## What it is

An open-source WisprFlow-style dictation app:
- **Hold left Option** (default) to record — release to transcribe and paste; combo hotkeys toggle instead
- **Offline transcription** via Whisper or Parakeet (no cloud calls)
- **Optional cleanup** with Ollama or an OpenAI-compatible provider (fix punctuation, casing, remove filler words)
- **Instant paste** into the frontmost app
- **Local history and recall**: search past dictations, ask questions across them and your meetings, and let agents search them through the [MCP server](docs/recall-and-mcp.md#mcp-server-for-agents)
- **Server mode** for phone access: record in browser over HTTPS (Tailscale), get transcript, copy to clipboard

## Documentation

- [Installation, upgrades, permissions, and autostart](docs/installation.md)
- [Models and transcript cleanup](docs/models.md)
- [Dictation, shortcuts, vocabulary, and history](docs/dictation.md)
- [Meetings, notes, speaker labels, and work prompts](docs/meetings.md)
- [Recall and MCP server for agents](docs/recall-and-mcp.md)
- [Configuration reference](docs/configuration.md)
- [Phone access](docs/phone-access.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Native GPUI migration](docs/gpui-migration.md)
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

Then open the DMG again and double-click **Install LocalFlow**. See the [installation guide](docs/installation.md) for rollback, runtime choices, VoiceOver/legacy installs, permissions, autostart, uninstall, and troubleshooting details.

**Windows:** download `Install LocalFlow.cmd` from the same release (or the Actions artifact) and double-click it.

## Getting started (launcher)

LocalFlow's native setup wizard checks your machine, helps select and download speech and cleanup models, and configures your microphone and hotkey. Audio and speech recognition stay local.

### Platform support

| Platform | Dictation, paste, autostart, notifications | Meetings |
| --- | --- | --- |
| macOS | Full support | Supported |
| Linux | Best-effort support | Disabled |
| Windows | Best-effort support | Disabled |

### macOS and Linux

Download the installer for the pinned release, check its SHA-256, then run it:

```sh
curl -fsSLO https://raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.sh && echo "29e4862fc9379e78bbf6c0cf2a95a4ba4edee6c459cd70f32853fae3c080e2a2  install.sh" | sh -c 'if command -v sha256sum >/dev/null 2>&1; then sha256sum -c -; else shasum -a 256 -c -; fi' && bash install.sh
```

To skip the optional Ollama cleanup-model install, use the `--no-ollama` variant:

```sh
curl -fsSLO https://raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.sh && echo "29e4862fc9379e78bbf6c0cf2a95a4ba4edee6c459cd70f32853fae3c080e2a2  install.sh" | sh -c 'if command -v sha256sum >/dev/null 2>&1; then sha256sum -c -; else shasum -a 256 -c -; fi' && bash install.sh --no-ollama
```

The installer is pinned to release `v0.2.7`. It downloads `localflow-0.2.7.tar.gz` from that release and verifies it against the release's `SHA256SUMS` before unpacking; on macOS it also verifies the native app archive before replacing the current app. See the [installation guide](docs/installation.md#macos-and-linux) for the full verification, checkout, override, and rollback behavior.

### Windows

Download the installer for the pinned release, check its SHA-256, then run it:

```powershell
Invoke-WebRequest -UseBasicParsing https://raw.githubusercontent.com/CortexRND/localflow/v0.2.7/install.ps1 -OutFile install.ps1; if ((Get-FileHash install.ps1 -Algorithm SHA256).Hash -eq '3F493CBC949BB004E11591C85A326A2AD25BE41AA6BB283749BB934DAFE4CA7A') { powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 } else { Write-Error 'install.ps1 checksum mismatch; not running it' }
```

Without git, the installer downloads `localflow-0.2.7.zip` from the `v0.2.7` release and verifies it against the release's `SHA256SUMS`. See the [installation guide](docs/installation.md#windows) for Ollama, checkout, and post-install setup details.

After installation, reopen setup to switch models at any time:

```bash
lf setup
```

## Usage

### Desktop app (local dictation)

```bash
localflow
```

- **Hold left Option**, speak, release — transcript pastes. Customize in `~/.localflow.toml`
- Text pastes into your frontmost app
- Run from terminal; watch for model download (~1s first run) and transcription timing

Continue with [models](docs/models.md), [dictation](docs/dictation.md), [meetings](docs/meetings.md), [recall and MCP](docs/recall-and-mcp.md), [configuration](docs/configuration.md), [phone access](docs/phone-access.md), and [troubleshooting](docs/troubleshooting.md).

## Architecture

- **localflow/config.py**: Load nested v2 TOML (and migrate legacy
  `~/.localflow.toml` files)
- **localflow/audio.py**: Record mono float32 via sounddevice
- **localflow/stt.py**: Speech-to-text front door; delegates to the providers below
- **localflow/providers/**: Pluggable STT (mlx-whisper, faster-whisper, Parakeet) and LLM (Ollama, OpenAI-compatible) providers, registered as entry points
- **localflow/cleanup.py**: Optional LLM polish through the configured LLM provider (graceful fallback to the raw transcript)
- **localflow/inject.py**: Paste text through the platform layer
- **localflow/platform/**: Per-OS paste, autostart, notifications and locking (`darwin.py`, `linux.py`, `win32.py`)
- **localflow/hotkey.py**: Global hotkey listener (pynput)
- **localflow/launchagent.py**: launchd LaunchAgent — run on login, stay always on
- **localflow/app.py**: Dictation entrypoint (`localflow`)
- **localflow/cli.py**: The `lf` command
- **localflow/history.py**: Local SQLite dictation history and retry clips
- **localflow/recall.py**: BM25 search and recall across history, transcripts and notes
- **localflow/meetings.py**: Meeting detection, transcription and notes
- **localflow/diarization/**: Optional meeting speaker labels and the opt-in voiceprint registry
- **localflow/dispatch.py**: Work-prompt files, review queue and Orca dispatch
- **localflow/mcp_server.py**: Read-only MCP server over stdio for agents
- **localflow/server.py**: FastAPI web server for phone access
- **localflow/static/index.html**: Single-page mobile app (no external assets)

## License

LocalFlow is licensed under the MIT License; see [LICENSE](LICENSE).
Dependencies retain their own licenses (for example, pynput is LGPL-3.0 and is
installed from PyPI rather than bundled).
