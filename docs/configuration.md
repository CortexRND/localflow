# Configuration reference

## Configuration

Configuration is stored at your platform's user config location:

- **macOS:** `~/Library/Application Support/localflow/config.toml`
- **Linux:** `~/.config/localflow/config.toml` (or `$XDG_CONFIG_HOME/localflow/config.toml`)
- **Windows:** `%LOCALAPPDATA%\localflow\config.toml`

Override the path with `LOCALFLOW_CONFIG`. An existing legacy `~/.localflow.toml`
is migrated automatically on first load and left in place. Use `lf config` to
inspect or edit it, and `lf secret` to manage API keys in your OS keyring
without putting them in the TOML file:

```console
lf config path
lf config show
lf config get llm.model
lf config set hotkey.key alt_l
lf secret set llm_api_key
lf secret status
```

The v2 file uses nested sections:

```toml
config_version = 2

[stt]
provider = "auto"                  # auto | whisper-cpp | faster-whisper | mlx-whisper | parakeet
model = "base"                     # tiny, base, small, medium, large-v3, large-v3-turbo (and .en variants)
# language = "en"                  # omit for autodetect (parakeet is English-only)
device = "auto"

[llm]
provider = "ollama"                # ollama | openai-compatible
base_url = "http://localhost:11434"
model = "llama3.2:3b"
# fast_model = "qwen2.5:1.5b"      # only light cleanup and automatic meeting titles
cleanup_enabled = true
cleanup_timeout = 120
num_ctx = 2048

[hotkey]
key = "alt_l"                      # bare key = hold-to-talk; combo = toggle
sounds = true

[paste]
method = "auto"

[dictation]
spoken_symbols = true              # "slash"/"dash"/"underscore" -> / - _
command_names = []
skills_dirs = ["~/.claude/skills", "~/.agents/skills"]
sample_rate = 16000
input_device = ""                  # empty = system default

[setup]
version = 0

[server]
host = "127.0.0.1"
port = 8756

[features]
meetings = true                    # macOS only; forced false elsewhere
hot_phrases = true                 # spoken trigger phrases expand into saved prompts
perf_metrics = true                # local timings in ~/.localflow/perf/events.jsonl (numbers and model names only)

[history]
enabled = true
keep_audio_clips = 5

[meetings]
watch = true
chunk_seconds = 30
min_busy_seconds = 12
auto_start = true
work_prompts = true
fireworks_model = "accounts/fireworks/models/kimi-k3"
prompts_dir = "~/projs/prompts/meetings"
vault_path = "~/projs"
notes_folder = "notes/meetings"
logs_folder = "notes/transcripts"
orca_repo = "path:/Users/you/projs/myrepo"
orca_agent = "claude"
capture_system_audio = false       # also transcribe remote participants (see docs/meetings.md)
system_audio_device = ""           # loopback input, e.g. "BlackHole 2ch"; empty = auto
default_template = "general"       # general | standup | one-on-one | your own
templates_dir = "~/.localflow/meeting_templates"
speaker_diarization = false        # Speaker 1..N instead of Others (see docs/meetings.md)
diarization_backend = "sherpa-onnx"
diarize_mic = false                # also tell apart voices on the microphone
max_speakers = 0                   # 0 = automatic; at most 10
speaker_recognition = false        # opt-in voiceprints; needs speaker_diarization
```

All keys are optional; defaults shown above apply.

Edit settings in the native desktop app (`lf hub --page settings`) or via the
CLI (`lf status`, `lf config`, `lf stt`, `lf llm`, `lf tweak`).

`stt.provider = "parakeet"` (or `"parakeet-onnx"`) uses NVIDIA Parakeet TDT
0.6B v2 int8 via `sherpa-onnx` across macOS, Linux, and Windows (no extra
packages required). It is a fixed checkpoint
(`csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8`), so `stt.model` is
ignored, and it is English-only, so `stt.language` autodetect does not apply.
Legacy `faster-whisper` and `mlx-whisper` provider IDs map transparently to the
native `whisper.cpp` backend.

For spoken slash-command behavior, see [Dictation](dictation.md#spoken-slash-commands). For model and cleanup choices, see [Models and transcript cleanup](models.md). For meeting keys, see [Meetings](meetings.md).
