# Configuration reference

## Configuration

Configuration is stored at `platformdirs`' user config location
(`~/.config/localflow/config.toml` on Linux and
`~/Library/Application Support/localflow/config.toml` on macOS). An existing
`~/.localflow.toml` is migrated automatically on first load and left in place.
Use `lf config` to inspect or edit it, and `lf secret` to manage API keys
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
provider = "auto"                  # auto | mlx-whisper | faster-whisper | parakeet
model = "base"                     # tiny, base, small, medium, large-v3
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

Open the local settings UI at
`http://127.0.0.1:8756/settings`, or run `lf ui` to open it in your browser.
The `lf status`, `lf stt`, and `lf llm` commands show status and manage the
configured speech-to-text and language-model providers.

`stt.provider = "parakeet"` uses NVIDIA Parakeet TDT 0.6B v2 via
[parakeet-mlx](https://github.com/senstella/parakeet-mlx) (Apple Silicon).
Install with `pip install -e '.[parakeet]'`. It is a fixed checkpoint
(`mlx-community/parakeet-tdt-0.6b-v2`), so `stt.model` is ignored, and it is
English-only, so `stt.language` autodetect does not apply.

For spoken slash-command behavior, see [Dictation](dictation.md#spoken-slash-commands). For model and cleanup choices, see [Models and transcript cleanup](models.md). For meeting keys, see [Meetings](meetings.md).
