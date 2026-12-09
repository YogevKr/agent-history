# agent-history

Unified search and viewer for [Claude Code](https://docs.anthropic.com/en/docs/claude-code), [Codex CLI](https://github.com/openai/codex), Pi, and Antigravity CLI session history.

Browse, search, and review your AI coding sessions from one place — with syntax-highlighted code blocks, a ledger-style conversation layout, and an interactive TUI picker.

## Install with Homebrew

```sh
brew install YogevKr/tap/agent-history
```

For other install methods, see [Install](#install).

## Features

- **Unified search** across Claude Code, Codex CLI, Pi, and Antigravity CLI sessions
- **Interactive TUI** — fzf-style session picker with in-app pager
- **Syntax highlighting** — code blocks rendered with [syntect](https://github.com/trishume/syntect)
- **Ledger layout** — clean `You │` / `Claude │` column format
- **Smart tool display** — tool calls show key arguments (file paths, commands, patterns)
- **Text wrapping** — long paragraphs wrap to terminal width
- **Dark/light themes** — auto-detected from terminal background
- **Resume sessions** — jump back into a session in its original CLI

## Install

```
cargo install --path .
```

Or build from source:

```
cargo build --release
# binary at target/release/agent-history
```

## Usage

```
# Interactive picker (default when run in a terminal)
agent-history

# Search sessions
agent-history "auth flow"

# Filter by source, directory, or time
agent-history --source claude --directory my-app --since 7d
agent-history --source pi --list
agent-history --source antigravity "auth flow"

# Show a specific session (non-interactive; full ID or unique prefix)
agent-history --show <session-id-or-prefix>

# Resume a session in its CLI (full ID or unique prefix)
agent-history --resume <session-id-or-prefix>

# Only sessions from current directory
agent-history --local
```

Sessions saved with the `teamcodex` provider resume through `tcx run`.
These sessions require TeamCodex and Codex CLI 0.157.0 or newer.
The launcher uses `--no-daemon` so the resumed process receives the proxy settings and token from TeamCodex.
Other Codex sessions continue to use `codex resume`.

### TUI Keys

| Key | Action |
|-----|--------|
| `j`/`k`, `Up`/`Down` | Navigate |
| `Enter` | Open session |
| `/` | Open search controls; use left/right for sections, type to narrow, space to toggle the selected row or visible scope, Esc to close |
| `Space`, `PgDn` | Page down |
| `PgUp` | Page up |
| `g`/`G` | Top / bottom |
| `r` | Refresh (re-read session file) |
| `q`, `Esc` | Back / quit |
| Type anything | Filter sessions |

## How It Works

agent-history reads local JSONL session files.

- **Claude Code**: `~/.claude/projects/*/sessions/*.jsonl`
- **Codex CLI**: `~/.codex/sessions/*.jsonl`
- **Pi**: `~/.pi/agent/sessions/<project>/*.jsonl`
- **Antigravity CLI**: `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`

Pi searches use all recorded branches in file order. Set `PI_CODING_AGENT_SESSION_DIR` to search a custom session directory.
The default session directory follows `PI_CODING_AGENT_DIR`.

The `--source agy` alias also selects Antigravity.
Antigravity CLI searches use `transcript.jsonl` when the full transcript is absent.
Session titles and workspace paths come from the local Antigravity summary database when available.
Resume uses `pi --session <file>` or `agy --conversation <id>`.

Sessions are loaded in parallel, deduplicated, and sorted by timestamp. The viewer parses markdown with [pulldown-cmark](https://github.com/raphlinus/pulldown-cmark), highlights code with syntect, and renders everything with raw [crossterm](https://github.com/crossterm-rs/crossterm) calls.

## Acknowledgements

The rendering approach — syntect syntax highlighting, ledger-style columns, terminal theme detection — is inspired by [claude-history](https://github.com/raine/claude-history) by [@raine](https://github.com/raine).

## License

MIT
