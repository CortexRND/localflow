# Recall and MCP server for agents

## Recall: ask across everything you've said

Ask "what did I tell Sarah about the budget?" or "when did we decide to drop the Windows
beta?" and get a short answer with numbered citations, drawn from your own dictation
history, meeting transcript logs and meeting notes:

```bash
lf recall "when did we decide to drop the Windows beta?" --since 30d
lf recall '"budget review"' --no-llm      # ranked passages only, no LLM call
lf recall "what did I tell Sarah?" --json --k 5
```

- `--since` takes `today`, `yesterday`, `7d`, `30d` or `YYYY-MM-DD`; `--k` (1–20) sets how
  many passages are retrieved. Put a phrase in quotes to rank exact matches higher.
- Retrieval is a built-in BM25 search (`rust/lf-ask`, no extra dependencies) rebuilt on
  each query; the index never leaves your machine. Only the top passages go to your
  configured LLM, which is told to answer from them alone and to say "I couldn't find
  that in your history." otherwise. If the LLM is down you still get the matching
  passages. With a cloud LLM provider those passages are sent to it, so use a local one
  if that matters.
- With `[history] enabled = false` dictations are skipped; meetings and notes still count.
- With `[meetings] speaker_diarization = true`, a citation from a
  meeting transcript may include `speaker` in `--json` output and the HTTP response: the
  label on the first line of the passage if that line has a timestamp and a label (Me,
  Others, Speaker 2 or a name). It is read from the transcript text, independent of
  recognition and without any voiceprint lookup. Ranking and the text output are unchanged.
- HTTP: `POST /api/recall {"question": ..., "since"?, "k"?, "llm"?}` returns
  `{answer, citations}`. It requires the API token (`X-Localflow-Token`), even from
  loopback. The desktop app's **Ask** page (`lf hub --page ask`) uses both the MCP server
  and `/api/recall`.

## MCP server for agents

`localflow-mcp` is a native Rust [MCP](https://modelcontextprotocol.io) server (`rust/localflow-mcp`)
that lets an agent (Claude Code, Claude Desktop, Cursor, …) search what you have dictated
and the work prompts generated from your meetings. It speaks MCP over stdio only (no
network port, no token), is read-only (it never writes under `~/.localflow`), never calls
an LLM itself, and never returns audio clips.

| Tool | What it does |
| --- | --- |
| `search_dictations` | Search or list recent dictations, spoken commands and transforms; filter by `since`/`until` (`today`, `yesterday`, `7d`, `YYYY-MM-DD`), `app` and `kind`. |
| `get_dictation` | Full final and raw text of one dictation by id. |
| `search_prompts` | Search or list meeting work prompts (title, meeting, body); filter by `status`. |
| `get_prompt` | Full body and status of one work prompt by id. |

Whatever the tools return is sent to the agent's model provider, so only connect clients
you are happy to share that history with. With `[history] enabled = false` the dictation
tools return an error and never open the history database; the prompt tools still work.

`localflow-mcp` is bundled alongside `lf-desktop` in every platform package:

- **macOS:** `~/Applications/LocalFlow.app/Contents/MacOS/localflow-mcp`
- **Linux:** `~/.local/bin/localflow-mcp` (symlink to `~/.local/share/localflow-preview/bin/localflow-mcp`)
- **Windows:** `%LOCALAPPDATA%\Programs\LocalFlow\localflow-mcp.exe` (added to user `PATH`)
- **From source:** `cargo build --manifest-path rust/Cargo.toml --locked --bin localflow-mcp`

Claude Code:

```bash
claude mcp add localflow -- /abs/path/to/localflow-mcp
```

Claude Desktop (`~/Library/Application Support/Claude/claude_desktop_config.json`, on
Windows `%APPDATA%\Claude\claude_desktop_config.json`) and Cursor (`~/.cursor/mcp.json` or a
project's `.cursor/mcp.json`) use the same JSON. GUI clients do not see your shell `PATH`,
so give the absolute path:

```json
{ "mcpServers": { "localflow": { "command": "/abs/path/to/localflow-mcp" } } }
```

Then ask, for example, "find what I dictated about the pricing page last week" or "show
pending work prompts from the Acme sync".
