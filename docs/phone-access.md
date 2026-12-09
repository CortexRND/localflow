# Phone access (Tailscale and iOS Shortcut)

## Setup

1. On **Mac**:
   ```bash
   localflow-server
   ```
   Server starts on http://0.0.0.0:8756 (config.server_port).

2. Install **Tailscale** on Mac and phone:
   - macOS: `brew install tailscale` → `tailscale up`
   - iOS: App Store → sign in with same account

3. On **Mac**, expose the server over HTTPS:
   ```bash
   tailscale serve --bg 8756
   ```
   Tailscale prints an HTTPS URL (e.g., `https://myhost.example.ts.net`).

4. Every route except the page itself needs the API token, including from
   the phone. Print it on the Mac with `lf token` (it changes each time the
   server starts), then on the **phone** open the URL once with the token:
   `https://myhost.example.ts.net/?token=<token>`. The page remembers the token
   on that device and drops it from the address bar; open it again with the
   new token after a server restart.
   - Large record/stop button
   - Speak, hit stop
   - Transcript appears
   - Tap copy-to-clipboard

## iOS Shortcut (alternative)

Create a Shortcut that POSTs audio to `/transcribe`:

```
1. Ask for audio
2. POST [HTTPS URL]/transcribe (multipart form: file parameter)
   with header  X-Localflow-Token: <output of `lf token`>
3. Parse JSON response: {"text": ..., "ms": ...}
4. Show text
```

Uploads are capped at 25 MB and decoded audio at `max_recording_seconds`
(default 20 minutes). The token rotates on every server start, so update the
Shortcut's header after restarting `localflow-server`. Requests without a valid
token get `401`.
