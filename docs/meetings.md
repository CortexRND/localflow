# Meetings, notes, speaker labels, and work prompts

## Meetings → work prompts → Orca

Meetings flow from detection to dispatched work without manual steps in between:

1. **Detect** — the watcher sees sustained mic use and (with `meeting_auto_start`) starts a session
2. **Transcribe** — audio is transcribed in chunks while the meeting runs
3. **Notes** — on stop, notes and a transcript log are written to the vault
4. **Prompts** — work prompts derived from the notes are written to `prompts_dir` and queued

Then review and dispatch them:

```bash
lf prompts list                  # queued prompts and their status
lf prompts list --status pending
lf prompts show <id>             # full prompt text
lf prompts approve <id>...       # pending -> approved
lf prompts reject <id>...        # pending -> rejected
lf prompts dispatch <id>...      # approved -> an Orca worktree per prompt
lf prompts dispatch --all --dry-run
```

Only `approved` prompts are ever dispatched — approval is the gate. Dispatch needs
`orca_repo` set and the Orca app running (`orca open`); if it isn't, nothing is
dispatched and prompts stay approved for a retry. Once dispatched,
`lf prompts show <id>` prints the worktree and the `orca terminal read` command for
following the agent.

A prompt whose dispatch failed can be retried: `lf prompts approve <id>` puts a
`failed` prompt back to `approved` and clears the previous attempt's error and
worktree. `dispatched` and `rejected` prompts cannot be re-approved.

`orca open` launches a GUI desktop app, so dispatch only works from a logged-in
desktop session — not over SSH and not from a headless cron.

The repo selector accepts `path:/abs/repo`, `name:<name>`, or `id:<repoId>`;
`path:` is the easiest to write by hand. List registered repos with
`orca repo list --json`.

## Meeting notes: notepad, templates, chat

The web UI's Meeting panel works like Granola's notepad (see
[Granola feature parity](granola-parity.md)):

- **Your notes** — jot rough notes before or during the meeting; they autosave to
  `POST /meeting/notes`. On stop the LLM *enhances* them from the transcript, keeping
  your headings, order and emphasis, then adds any template sections you didn't cover.
  Your raw notes are also kept at the bottom of the transcript log.
- **Templates** — pick General, Standup or 1:1 before starting (`template` on
  `POST /meeting/start`; default `[meetings] default_template`). Add your own by dropping
  Markdown files into `templates_dir` (`~/.localflow/meeting_templates/`); a file with the
  same name as a built-in replaces it:

  ```markdown
  ---
  name: Customer call
  description: Discovery call with a prospect.
  ---
  Focus on what the customer said, not what I said. Quote numbers exactly.

  ## Pain Points
  Bulleted list of problems the customer described, in their words.

  ## Next Steps
  Bulleted list with owner and date.
  ```

  Text before the first `## ` header is general guidance; each `## ` header is a section
  and the text under it tells the LLM what goes there.
- **Ask the transcript** — after a meeting is saved, ask questions about it
  (`POST /meeting/chat {"question": ...}`). Answers come from the last saved transcript
  log (or the newest one in the vault after a restart) via the configured LLM provider.

**Remote participants (system audio).** By default only the mic is recorded, so the
transcript is mostly you. Set `[meetings] capture_system_audio = true` to also
transcribe what the machine plays; segments are then tagged **Me** (mic) or **Others**
(system audio) in the live log, the transcript log and the LLM prompts.

- **macOS 13+ (ScreenCaptureKit):** `pip install -e '.[system-audio]'`, then grant
  *Screen Recording* to the Python binary running LocalFlow (System Settings → Privacy &
  Security). No virtual device needed.
- **Fallback (BlackHole):** `brew install blackhole-2ch`, create a *Multi-Output Device*
  in Audio MIDI Setup with your speakers/headphones + BlackHole, make it the system
  output, and set `system_audio_device = "BlackHole 2ch"`. On Linux use a PulseAudio /
  PipeWire `.monitor` source; on Windows "Stereo Mix".

If system audio can't be opened the meeting still records the mic and the panel shows
"mic only — system audio unavailable" (hover for the reason). Wear headphones: on
speakers the mic also hears the remote side, which then appears twice. To tell remote
participants apart, see [Speaker labels](#speaker-labels-and-recognition)
below.

The Hub's Meetings page offers the same features (`lf hub` or menu bar → Meeting notes…).

## Speaker labels and recognition

Off by default. With `[meetings] speaker_diarization = true`, LocalFlow tells the voices
in a meeting apart and writes **Speaker 1**, **Speaker 2**, … instead of **Others**. The
default macOS install is the Rust app: it serves the speaker routes below
but does not label meetings. Labels come from the Python runtime (`lf`, `localflow`) or
from an `lf-rs serve` built with `--features diarize`; for Rust see
[rust/README.md](../rust/README.md#speaker-labels). Python setup: use a Python install
(`LOCALFLOW_RUNTIME=python bash install.sh`), then, from the LocalFlow source folder with
its virtualenv active (`~/.localflow/app` for the installer, or your own checkout):

```bash
cd ~/.localflow/app && source .venv/bin/activate
pip install -e '.[diarization]'                  # sherpa-onnx runtime; not installed by default
lf speakers download                             # two ONNX models (~34 MB), checksum-verified
lf config set meetings.speaker_diarization true
lf speakers status                               # models, runtime and flags (offline)
```

The Hub's **Models & keys** page has a **Speaker labels** card for the same models:
its status (checked offline), **Download** with progress and **Cancel**, **Verify**, and
**Remove…**. Remove is unavailable while `speaker_diarization` is on.

- **What gets labelled.** Enable `capture_system_audio = true` to label remote voices
  on the system-audio stream. Enable `diarize_mic = true` to also label voices on the
  microphone (several people in one room).
  A stream where fewer than two voices are found keeps **Me** / **Others**.
  `max_speakers` caps the count per stream (0 = automatic, at most 10).
- **When.** Labels are applied when the meeting stops; the live log stays Me/Others.
  Settings are read when a meeting starts. A running Python server picks up file edits to
  `speaker_diarization`, `diarize_mic` and `speaker_recognition` for the next meeting; edits to
  `max_speakers` and `diarization_backend` need a server restart. A Rust
  server reads all five keys from the file at each meeting start.
- **If it can't run.** Models are never downloaded on their own. Without the extra or the
  models, or if labelling fails or takes longer than 20 s at stop, the meeting is saved
  with Me/Others as before.
- **Fixing labels.** With the server running:

  ```bash
  lf meeting speakers                       # ids, labels and talk time of the last saved meeting
  lf meeting rename-speaker S2 "Sarah"      # rewrites that label in the transcript log
  lf meeting merge-speakers S3 S1           # S3 was the same person as S1
  ```

  Each takes an optional meeting id first (the `meeting_id` in the transcript log's
  frontmatter). The notes file is not rewritten.
- **Speaker file.** Each saved meeting with speaker labels gets
  `~/.localflow/meetings/<meeting_id>.json` with speaker ids, labels, names, talk time,
  segment timings and file paths, but no transcript text or audio. It is written whether
  or not recognition is on, is what rename and merge use, and is kept until you delete it.

**Recognising people (opt-in, biometric).** Without recognition no voice embedding is
persisted: embeddings stay in memory during the meeting and are dropped at stop.
`speaker_recognition = true` (needs `speaker_diarization`) is a separate switch that keeps
*voiceprints*. At stop, each relabelled speaker (a **Speaker N**) is compared with the
enrolled voiceprints and takes the enrolled name only on a confident match; a stream left
as **Me** / **Others** is never matched. With both switches on and the server running:

```bash
lf config set meetings.speaker_recognition true
MEETING_ID=paste-meeting-id-here     # printed by `lf meeting speakers`; saved with recognition on
lf speakers enroll "Sarah" --from-meeting "$MEETING_ID" --speaker S2
lf speakers enroll "Alex" --record 30      # or: --file clip.wav (up to 25 MB and 300 s)
lf speakers list
lf speakers rename "Sarah" "Sarah K"
```

- **Where it is stored.** Voiceprints live in `~/.localflow/speakers/` (`registry.json`
  plus one `.npy` per person). While recognition is on, each labelled meeting's speaker
  file also keeps one voiceprint per speaker, named or not; that is what `--from-meeting`
  reads. Files are owner-only (0600 in 0700 folders on macOS and Linux), not encrypted,
  and never expire on their own. Voiceprints are never written to the vault; speaker labels
  and names are, as part of the transcript log and notes. Enrollment audio is not kept: it
  is decoded in memory, except that an M4A/MP4 that needs seeking is copied briefly into
  `~/.localflow/speakers/` and deleted after decoding. A voiceprint identifies a person;
  only enroll people who agreed to it.
- **Turning it off** stops matching and stops voiceprints being stored from that moment,
  including for a meeting already running. It deletes nothing: earlier voiceprints and
  speaker files stay on disk.
- **Forgetting** needs both `speaker_diarization` and `speaker_recognition` on (every voice
  command is refused otherwise), so forget before switching either off:

  ```bash
  lf speakers forget "Sarah"            # one person
  lf speakers forget --all              # everyone
  ```

  It removes the voiceprint and erases the stored voiceprints from every saved meeting, so
  earlier meetings can no longer be used with `--from-meeting`. Names already written in
  transcripts and the speaker files' other details stay.
- **Export.** `lf speakers export ~/speakers-backup` copies the voiceprints to a new or
  empty folder outside the vault; there is no import. Enrolling from audio and exporting
  only work against a server on this computer.
- **What leaves the machine.** Analysis is local and offline, and voiceprints are never
  sent to an LLM or exposed over MCP. Speaker labels and names are transcript text, so the
  configured LLM provider gets them for notes, titles, meeting chat and Recall; that is a
  cloud service if you chose one. Separately, with `work_prompts = true` (the default) and
  a Fireworks API key set, the notes, which can contain those names, are sent to Fireworks
  to generate work prompts, even when the LLM provider is local.

`lf-rs` has the same `meeting` and `speakers` commands, except `speakers download`.

HTTP, all with the API token (`X-Localflow-Token`): `GET /api/diarization/status`,
`POST /api/diarization/download` (Python only); `GET /api/meetings/{meeting_id}/speakers`,
`PUT /api/meetings/{meeting_id}/speakers/{speaker_id} {"name": ...}`,
`POST /api/meetings/{meeting_id}/speakers/merge {"from": ..., "into": ...}`. With
recognition on (`{ref}` is a voiceprint id or an enrolled name):

| Method and path | What it does |
| --- | --- |
| `GET /api/speakers` | List enrolled people |
| `POST /api/speakers {"name": ..., "meeting_id": ..., "speaker_id": ...}` | Enroll from a meeting; or multipart `file` + `name` from audio (this computer only) |
| `PATCH /api/speakers/{ref} {"name": ...}` | Rename (later meetings only) |
| `DELETE /api/speakers/{ref}`, `DELETE /api/speakers` | Forget one person, or everyone |
| `GET /api/speakers/export` | ZIP of the voiceprints (this computer only) |
