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

Manage them on the Hot Phrases page of the LocalFlow Hub:

```bash
lf phrases                  # open the Hub on Hot Phrases
lf hub --page "Hot Phrases" # the same, through the Hub command
```

On macOS the Hub is one native window owned by the main LocalFlow app. With
the Python app, the menu bar's "Hot Phrases…" opens that window. `lf phrases` and `lf hub`
reach it too (bringing it forward if it is already open): with the default
LocalFlow.app they hand the page to the running app, or start it; with an older
separate LocalFlow Preview installed and LocalFlow set up, they open the
preview; `--legacy` opens the usual window (see
[History & insights](#history--insights)). The Hot Phrases page has a searchable list on the left (one row per
phrase with an on/off dot) and an editor on the right: "When I say", "Type
this", an Enabled switch, Delete with Undo, and a "Try it" preview that shows
what dictation would paste and which triggers matched. Edits autosave as you
type; an invalid edit stays in the editor with an inline message and is
never lost when you navigate.

`lf phrases install-app` is optional: it writes a `LocalFlow Hot Phrases.app`
compatibility alias in `~/Applications` that simply opens the Hub on that
page (`lf phrases uninstall-app` removes it). The installer does not create it.

Elsewhere (or if PyObjC is missing on macOS) a simpler Tk window opens
as a fallback. It keeps the classic layout — an entry list plus explicit
Save/Revert buttons and a confirm dialog on delete; the sidebar,
autosave and undo design above is macOS-only. The fallback needs
tkinter (`sudo apt install python3-tk` on Linux, or
`brew install python-tk@3.X` for a Homebrew Python).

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

Open the native hub with `lf hub` to browse history, edit the dictionary and
cleanup styles, or review the selected models. The native GPUI app
([`rust/lf-desktop`](../rust/lf-desktop/README.md)) is the default macOS
LocalFlow.app since v0.2.6. When `~/Applications/LocalFlow.app` is that app,
`lf hub`, `lf phrases`, `lf setup` and first run open it (handing the request
to the running app, or starting it), because that app runs dictation itself.
On Linux and Windows the GPUI app is still the separate LocalFlow Preview: if
you installed it, `lf hub` and `lf phrases` open it once LocalFlow is set up,
while `lf setup` and any window on a machine that hasn't been set up yet keep
the usual setup wizard and windows. On Windows, `lf` finds the preview in
`%LOCALAPPDATA%\Programs\LocalFlow Preview` (unzip the `LocalFlow Preview` folder
there). An older `LocalFlow Preview.app` on macOS is still found when the main
app is not the GPUI app. If something is wrong with the GPUI app, they say so
once and open the usual window. Without it, nothing changes.
`--legacy`, `LOCALFLOW_RUNTIME=python` or `LOCALFLOW_UI=legacy` always opens the
usual window. `--gpui` asks for the GPUI app explicitly. On Linux and Windows,
`lf setup --gpui` opens the preview's own setup wizard; that wizard offers the
native app's speech models, which the Python runtime that handles dictation may
not be able to run. This needs `lf` v0.2.3 or later (the standard install or a
source install); v0.2.2 and earlier don't have this choice and always open the
usual window. The CLI can search and manage history without opening the hub:

```bash
lf history list
lf history search "project update"
lf history --limit 20 --search "project update"
lf history copy 12
lf history raw last
lf history raw 12
lf history retry 12
lf history delete 12
lf history clear --yes
lf stats
```

`lf perf` summarizes the local speed ledger (`~/.localflow/perf/events.jsonl`,
numbers and labels only, never your text): per kind count, failure rate, p50/p95
of each stage, median real-time factor and model load times, with a hint when
dictation p95 exceeds 1.5 s. The server serves the same JSON at
`GET /api/perf?window=24h|7d|30d` (token required).

```bash
lf perf                  # last 7 days, as a table
lf perf --window 24h     # or 30d
lf perf --json           # raw summary JSON
lf perf --clear          # delete the ledger
```
