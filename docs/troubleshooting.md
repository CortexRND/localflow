# Troubleshooting

## First run is slow

- **Symptom**: 5–30s delay before recording starts
- **Cause**: The native STT engine (`whisper.cpp` or `parakeet-onnx`) downloads and loads the speech model weights into your Hugging Face cache on first use
- **Fix**: Watch progress in the LocalFlow setup wizard or **Models & keys** page; subsequent runs are fast (~100–500ms transcription per 10s audio)

## Ollama cleanup unavailable

- **Symptom**: Text doesn't get cleaned; appears in raw transcript
- **Cause**: Ollama service not running or model not pulled
- **Fix**:
  - `ollama serve` in another terminal
  - `ollama pull qwen2.5:1.5b` (or your configured model)
  - If unavailable, raw transcript is returned (no error; graceful fallback)

## Paste or global shortcuts don't work on macOS

- **Symptom**: Text recorded and transcribed but not pasted, or the shortcut doesn't trigger
- **Cause**: Missing **Accessibility** or **Input Monitoring** permission (or a stale ad-hoc signature entry after an upgrade)
- **Fix**: Open System Settings → Privacy & Security → **Accessibility** / **Input Monitoring** (and **Microphone**), remove any stale LocalFlow entry, and add `~/Applications/LocalFlow.app` again
