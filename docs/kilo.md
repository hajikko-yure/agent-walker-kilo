# Kilo Code

## Where the data comes from

Two local stores, both read into the one `Kilo` tab (auto-detected):

- **SQLite store (`kilo.db`)**: `~/.local/share/kilo/kilo.db` and
  `kilo-<channel>.db` (overridable with `KILO_HOME` or `$XDG_DATA_HOME/kilo`,
  and `KILO_DB` for a specific file). Shares OpenCode's schema and read-only
  SQLite bounds; see [opencode.md](opencode.md) for table and safety details.
- **Legacy task store (`tasks/<task-id>/ui_messages.json`)**: editor extension
  global storage (`<config>/<editor>/User/globalStorage/kilocode.kilo-code/tasks`,
  covering `Code`, `Code - Insiders`, `Cursor`, `Windsurf`, `VSCodium`,
  `Antigravity`, `Kiro`, `Trae`, `Positron`), remote server directories
  (`~/.vscode-server`, `~/.vscode-server-insiders`, `~/.cursor-server`), and
  legacy CLI tasks (`~/.kilocode/cli/global/tasks`). Overridable with
  `KILO_STORAGE_DIR` (uses `<dir>/tasks` if present, otherwise `<dir>` itself).

**Input bounds.** Only regular files are opened; a symlink to one is followed,
while a FIFO or device counts as an unreadable file. Legacy JSON files larger
than 64 MiB, or holding more than 262,144 JSON array elements and object
entries, are skipped as parse errors. Timestamps before 1970 or from year
3000 on are treated as missing. An id or name longer than 1,024 bytes, or a
path longer than 4,096, is treated as missing.

## What's captured

- **SQLite (`kilo.db`)**: token usage, models, projects, turn durations, tools,
  forks, and activity via the same reader as OpenCode.
- **Legacy tasks (`ui_messages.json`)**:
  - **Token usage** from `say` / `api_req_started` entries (`tokensIn`,
    `tokensOut`, `cacheWrites`, `cacheReads`, `reasoningTokens`). Entries with
    `apiProtocol: "openai"` report `tokensIn` inclusive of cached reads, so
    fresh input is `tokensIn - cacheReads`; other protocols keep `tokensIn` as
    fresh input. Zero-token calls are skipped.
  - **Model & project** from the entry payload when present, falling back to
    sibling `history_item.json` / `task_metadata.json` (`workspace`, `cwd`,
    `model`, `modelId`).
  - **Tools** from `say: "tool"` / `ask: "tool"`, `ask: "command"`, and
    `ask: "use_mcp_server"`.
  - **Sessions / activity / hourly** from message timestamps (`ts`, Unix ms or
    RFC3339).

## Cost

Priced from LiteLLM by model name like every other provider. Per-message or
per-request `cost` values recorded in logs are ignored for consistency.

## Caveats

- Legacy task logs do not carry per-request completion timestamps, so turn
  durations come from SQLite sessions only.
- Duplicate task ids found across multiple legacy roots are deduplicated per
  message index.
