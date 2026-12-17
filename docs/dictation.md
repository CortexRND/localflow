# Dictation, shortcuts, vocabulary, and history

## Shortcuts

The default hold key records dictation. Double-tap it to lock recording;
press Esc to cancel. The shortcut card in setup lists the configured paste-last,
Command Mode, Polish, and prompt-engineering keys. On macOS, the defaults are
Right Option for Command Mode, Ctrl+Option+1 for Polish, Ctrl+Option+2 for
prompt engineering, and Ctrl+Cmd+V to paste the last transcript. On other
platforms, paste-last defaults to Ctrl+Shift+V. Set a shortcut to an empty
string in `[hotkey]` to disable it. `max_recording_seconds` defaults to 1200;
set it to 0 for no duration limit.

## Command Mode & transforms

Hold the configured Command Mode key, speak an instruction, and release it.
LocalFlow transcribes the instruction and applies it to the selected text, or
writes the requested text when there is no selection. Polish rewrites selected
text without changing its meaning; prompt engineering turns selected notes
into a structured prompt. These actions require a configured local or
OpenAI-compatible LLM. Audio, selection capture, and paste actions remain
local to the machine.

## Spoken formatting

When `[dictation].spoken_punctuation` is enabled, say “new line” or “new
paragraph” to add line breaks, or dictate punctuation such as “comma,”
“question mark,” and “period.” “Scratch that” removes the preceding
sentence or clause. The setting defaults to `true`.

## Spoken slash-commands

Dictation turns "slash" into `/` and, when the words after it exactly match a
registered command name, snaps them to that name's registered spelling:

| Dictated | Pasted (with `skill_part`, `candidate-solutioning` registered) |
| --- | --- |
| `slash skill part.` | `/skill_part` |
| `run slash candidate solutioning with these args` | `run /candidate-solutioning with these args` |
| `slash unknown words` | `/unknown words` |
| `we discussed candidate solutioning today` | unchanged |

Registered names are `command_names` plus the subdirectory names of each
`skills_dirs` entry (the `<skills>/<name>/SKILL.md` layout). Only exact word
sequences match — no fuzzy matching, so `candidate solution` is never rewritten
to `/candidate-solutioning` — the separator comes verbatim from the registered
name (`-` vs `_`), the longest registered name wins on overlap, and only
sentence punctuation trailing a command at the end of the dictation is dropped.
Meeting transcripts are never touched.

## Hot phrases

Hot phrases let you paste a saved long prompt by speaking a short trigger
mid-dictation: say "review checklist" and the saved review prompt is pasted
instead. Entries live in `~/.localflow/hot_phrases.json`; the desktop app
re-reads the file when it changes, so edits apply without a restart.

Manage them on the **Snippets** (Hot Phrases) page of the LocalFlow desktop app:

```bash
lf hub --page "Hot Phrases"
```

The Snippets page has a searchable list on the left (one row per phrase with an
on/off dot) and an editor on the right: "When I say", "Type this", an Enabled
switch, Delete with Undo, and a "Try it" preview that shows what dictation would
paste and which triggers matched. Edits save cleanly; an invalid edit stays in
the editor with an inline message and is never lost when you navigate.

Matching is on normalized words (case and punctuation are ignored), whole
words only — "reviews checklist" does not trigger "review checklist". A
trigger spoken on its own ("Review checklist.") is pasted verbatim —
Ollama cleanup and spoken symbols are skipped so the prompt is pasted
exactly as saved. Mid-sentence, the trigger is expanded in place after
cleanup, and the expansion itself is never symbol-converted ("slash"
inside a saved prompt stays literal). Set `hot_phrases = false` to
disable.

## Dictionary

The local dictionary supplies vocabulary to speech recognition and can
correct commonly misheard words before cleanup. It lives at
`~/.localflow/dictionary.json` and is separate from the hot-phrase store.

```bash
lf dict list
lf dict add LocalFlow
lf dict add --from "local flow" --to "LocalFlow"
lf dict remove LocalFlow
lf dict import vocabulary.csv
```

Imports accept CSV words or `from,to` replacements (with optional headers)
and JSON in the dictionary file's shape. Entries are trimmed, and
case-insensitive duplicates are skipped.

## History & insights

LocalFlow stores dictations, commands, and transforms in
`~/.localflow/history.sqlite`. Successful dictations include word counts,
WPM, daily totals, streaks, and top-app summaries. Raw transcripts remain
available alongside the final text. Failed dictations can be retried from a
private local audio clip; configure `[history].keep_audio_clips` to choose how
many successful clips to retain. History is enabled by default. Agents can
search it read-only through the [MCP server](recall-and-mcp.md#mcp-server-for-agents).

Open the native GPUI desktop app ([`rust/lf-desktop`](../rust/lf-desktop/README.md))
with `lf hub` to browse history, edit the dictionary and cleanup styles, or
review the selected models. `lf hub` discovers the installed `lf-desktop`
binary (on macOS `~/Applications/LocalFlow.app`, on Linux
`~/.local/share/localflow-preview`, on Windows
`%LOCALAPPDATA%\Programs\LocalFlow`, or an explicit absolute
`LOCALFLOW_DESKTOP_BIN`) and hands the page request to the running app or
starts it.

The CLI can search and manage history without opening the desktop window:

```bash
lf history list
lf history search "project update"
lf history --limit 20 --search "project update"
lf history copy 12
lf history raw last
lf history raw 12
lf history delete 12
lf history clear --yes
lf history stats
```

Local timings are recorded in `~/.localflow/perf/events.jsonl` (numbers and
labels only, never your text) and served at `GET /api/perf?window=24h|7d|30d`
(token required).
