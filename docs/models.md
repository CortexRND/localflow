# Models and transcript cleanup

## Choosing models

The speech model controls transcription speed, accuracy, memory use, and
download size. The native GPUI setup wizard recommends a model for your
hardware, and you can switch later from **Models & keys** or via `lf hub --page setup`.

From the CLI, manage speech models and LLM providers with `lf stt` and `lf llm`:

```bash
lf stt list
lf stt download fw-tiny               # downloads GGML weights for whisper.cpp
lf stt download parakeet-v2           # downloads ONNX weights for parakeet-onnx
lf stt use whisper-cpp small          # selects Whisper small (faster-whisper / mlx-whisper aliases also work)
lf llm list
lf llm use ollama --model llama3.2:1b
lf llm test
```

Non-Ollama OpenAI-compatible providers are configured and tested with `lf llm use`
and `lf llm test` (or in **Models & keys**); their models are managed by that
provider rather than downloaded by LocalFlow.

Transcript cleanup is optional. Select an Ollama model in setup or **Models &
keys**; cleanup models require Ollama and additional disk space and memory.
Choose **No cleanup** (`[cleanup].level = "none"`) to keep the raw transcript
and avoid the extra model.

### Set up a fast local model for dictation

On a machine with around 16 GB of RAM or more, setup recommends `llama3.2:3b`
as the main model with `qwen2.5:1.5b` as the fast model: in our CPU benchmark
of 16 dictation scenarios, `qwen2.5:1.5b` cleaned light dictation about twice
as fast as `llama3.2:3b` and passed more scenarios. For heavier general text
tasks, `qwen2.5:7b` or `llama3.1:8b` are alternatives as the main model; try
`qwen2.5:3b` as the fast model for multilingual dictation. These are starting
points: leave memory for speech recognition and the OS rather than putting a
27B model on the dictation path.

```bash
ollama pull qwen2.5:7b
ollama pull qwen2.5:1.5b
```

Edit the existing sections in your [LocalFlow config file](configuration.md):

```toml
[llm]
provider = "ollama"
base_url = "http://localhost:11434"
model = "qwen2.5:7b"
fast_model = "qwen2.5:1.5b"
cleanup_enabled = true

[cleanup]
level = "light"
```

`fast_model` is optional and uses the same provider and URL as `model`. Leave it
unset or empty to use `model` for everything, as before. If you use the CLI,
you can also set it with `lf config set llm.fast_model qwen2.5:1.5b`. Medium cleanup, voice
commands, selection transforms, meeting notes, transcript Q&A and Recall
answers still use `model`. Whole-utterance hot phrases expand without LLM
generation, dictionary replacements are deterministic, and hotkey dictation skips
cleanup for transcripts under five words (HTTP uploads can clean shorter text).
Switching providers or endpoints through LocalFlow clears the saved `fast_model`,
so set it again afterward if you want to use one.

On a 4–15 GB machine, use a single small model: run
`ollama pull qwen2.5:1.5b` (the installer's default), set
`model = "qwen2.5:1.5b"` and leave `fast_model` empty; `qwen2.5:0.5b` is an
even lighter option for low-RAM machines. Or set
`[cleanup].level = "none"` to skip dictation cleanup altogether. A local Ollama
configuration does not change the separate Fireworks meeting work-prompt
feature: if you have a Fireworks key configured and want all meeting processing
offline, set `work_prompts = false` under `[meetings]`.

## Cleanup levels & styles

Cleanup level controls how much the optional local language model changes a
transcript: `light` fixes dictation errors without rewording, while `medium`
may lightly rephrase awkward sentences. The setup wizard and the **Style** page
let you choose; the default is `light`. Choosing **No cleanup** disables the LLM
step.

Style is selected by the frontmost app category (work, email, personal, or
other) and can be configured in `[cleanup]`:

```toml
[cleanup]
level = "light"
styles_enabled = true
style_work = "formal"
style_email = "formal"
style_personal = "casual"
style_other = "formal"
app_overrides = ["com.example.editor=work"]
```
