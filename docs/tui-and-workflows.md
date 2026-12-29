# Interactive TUI, Workflows & Built-in Tools

`perturn` opens an interactive full-screen terminal UI (`perturn-tui`) built on `ratatui` with streaming syntax-highlighted Markdown, inline graphs and images, non-blocking message queuing, interactive subagents, and a full set of slash commands.

---

## Keyboard Shortcuts

### Prompt Composition & Turn Control

| Shortcut | Action |
| --- | --- |
| `Enter` | Submit prompt when idle. **While a turn is actively running**, queues your message as a follow-up (shown in a live queue pill above the prompt) and auto-dispatches it as soon as the current turn settles. |
| `Shift+Enter` | Insert a newline into the prompt without submitting. |
| `Ctrl+Enter` / `Alt+Enter` | **Mid-turn steer:** inject a live correction into the currently running turn between tool steps without aborting work in progress. |
| `Backspace` (empty prompt) | Pop the most recently queued follow-up message back into the editor so you can edit or cancel it. |
| `Esc` | Close active popup/modal, or abort an actively streaming turn. |
| `Ctrl+G` | Open the current prompt draft in your `$VISUAL` / `$EDITOR` and load it back on save. |
| `Ctrl+V` | Paste an image directly from the OS clipboard (Windows / macOS / Linux) into the active prompt. |
| `Shift+Tab` | Cycle reasoning effort (`off` → `low` → `medium` → `high` → `max` → `off`). |

### Navigation, Inspection & Selection

| Shortcut | Action |
| --- | --- |
| Mouse drag | Highlight any text in the transcript and automatically copy it to the OS clipboard (via native clipboard + OSC 52). |
| `Ctrl+C` | Copy selection if text is highlighted; otherwise clear input or exit when pressed twice. |
| `PageUp` / `PageDown` / Mouse wheel | Scroll the conversation transcript. |
| `Ctrl+T` | Expand or collapse model thinking / reasoning blocks. |
| `Ctrl+O` | Expand or collapse tool execution cards, unified file diffs, and inline image previews. |
| `↓` (empty prompt) + `Enter` | Move focus to the live **Subagents** strip below the composer, pick a running or finished subagent, and enter its child session transcript (`Esc` returns to the parent session). |
| `Tab` | Accept the highlighted slash-command, `/model`, or `@file` autocomplete suggestion. |

---

## Slash Commands

Type `/` in the composer to open interactive autocomplete for all built-in commands, plugin commands, and discovered `SKILL.md` skills.

### Models, Modes & Reasoning

| Command | Usage & Description |
| --- | --- |
| `/model` | Open the scrollable, searchable model picker modal across all models available on the active provider. |
| `/model <query>` | Multi-token case-insensitive substring autocomplete (e.g., `/model claude son` matches `anthropic/claude-sonnet-4`). Pressing `Enter` selects the model immediately. |
| `/mode <agent\|ask\|plan\|edit>` | Switch the active typed `TurnMode`. `agent` = full coding tools; `ask` = read-only Q&A; `plan` = read-only architectural planning; `edit` = scoped editing. |
| `/plan` | Quick toggle into or out of read-only Plan Mode. |
| `/effort [off\|low\|medium\|high\|max]` | Inspect or set the reasoning effort level (equivalent to cycling with `Shift+Tab`). |
| `/sandbox [off\|read-only\|workspace-write\|workspace-offline]` | Cycle or set the OS shell command sandbox mode (live indicator shown in the TUI footer). |

### Coding Workflows, Worktrees & Parallelism

| Command | Usage & Description |
| --- | --- |
| `/init` | Inspect the repository structure, languages, build/test commands, and conventions, then draft or update a concise `AGENTS.md` at the workspace root. |
| `/review [ref]` | Review uncommitted local `git diff` changes (or changes against `<ref>`, e.g., `/review main` or `/review HEAD~3`) for correctness, security, and test coverage. |
| `/batch <goal>` | Decompose a large goal into independent, non-overlapping subtasks and run them concurrently inside isolated `git worktree` agents (requires `AGENT` mode; live progress appears in the Subagents strip as `wt:<label>`). |
| `/worktree [subcmd]` | Manage isolated git worktrees directly from the TUI: `/worktree list`, `/worktree create [label]`, `/worktree diff <name>`, `/worktree merge <name> [--remove]`, `/worktree remove <name>`, `/worktree prune [--all]`. |
| `/diff` | Open the interactive working-tree unified diff viewer modal (`git status` + hunks). |
| `/rewind` | Open the pre-turn checkpoint picker and restore workspace files to any earlier turn boundary. |
| `/queue [list\|clear]` | Inspect or clear queued follow-up prompts waiting for the current turn to settle. |

### Sessions, History & Context

| Command | Usage & Description |
| --- | --- |
| `/new` (or `/clear`) | Start a fresh persisted session in the current workspace. |
| `/resume` | Open the interactive session picker modal to resume an earlier session. |
| `/sessions` | List recent persisted sessions for the current workspace. |
| `/fork [title]` | Fork the current SQLite session at the latest message into a new independent branch session. |
| `/export [path]` | Export the current session transcript to a clean Markdown file (defaults to `./perturn-export-<id>.md`). |
| `/compact` | Compact older conversation history into a concise summary checkpoint (uses `fast_model` from `config.toml` when configured) and report messages/bytes saved. |
| `/context` | Show a breakdown of current context window utilization (system prompt, rules/skills, tools, conversation history). |
| `/cost` | Display cumulative session token counts, cache read/write tokens, and reported spend. |
| `/router` | Open the router telemetry & model-selection summary view (populated when connected to a Perturn router). |

### Memory, Tasks, MCP & Plugins

| Command | Usage & Description |
| --- | --- |
| `/memory` | Open the persistent workspace/user memory viewer and manage saved facts. |
| `/tasks` | View, inspect output from, or stop background shell tasks (`run_background`). |
| `/mcp` | Open the interactive MCP Manager modal (toggle Perturn MCP Proxy, inspect tools & SHA-256 pins, toggle `Allow / Ask / Deny`, authenticate servers). Subcommands: `/mcp list`, `/mcp add`, `/mcp auth`, `/mcp approve`, `/mcp remove`, `/mcp proxy`. |
| `/plugins` (or `/plugin`) | Open the interactive Plugins Manager modal to enable/disable plugins, inspect SHA-256 pins, and approve drifted plugins. |
| `/<skill-name> [args]` | Invoke any discovered `SKILL.md` skill directly as a slash command (for example `/rust-perf` or `/release-notes`). |

### Display & Exit

| Command | Usage & Description |
| --- | --- |
| `/theme [dark\|light]` | Toggle between Dark and Light themes (updates full terminal background and contrast palette). |
| `/graphics [auto\|kitty\|iterm2\|sixel\|half-block]` | Cycle or set the inline terminal image protocol (auto-detected by default). |
| `/thinking` | Toggle visibility of model reasoning/thinking blocks. |
| `/tools` | Toggle expanded tool call diffs and inline previews. |
| `/help` | Show in-TUI command and keybinding reference. |
| `/exit` (or `/quit`) | Exit the TUI cleanly (all session history is already saved in SQLite). |

---

## Prompt Modifiers: `@file` and `!shell`

- **`@<path>` fuzzy file picker:** Type `@` anywhere in the composer to search workspace files (respecting `.gitignore`) and attach paths directly into your prompt.
- **`!<command>` inline shell escape:** Start a prompt with `!` (e.g., `!git status` or `!cargo test --lib`) to run a local shell command immediately without consuming an LLM turn, displaying the output right in the transcript.

---

## Visual Capabilities in the Terminal

### Streaming Markdown, Thinking & Syntax Highlighting
Assistant responses stream token-by-token with fenced code blocks highlighted natively via `syntect`. Active reasoning deltas render cleanly in a transient thinking status row (with live preview and duration) so interleaved reasoning never splits assistant lines; press **`Ctrl+T`** at any time to expand or collapse full thinking blocks.

### Native Unicode Graphs
`perturn-tui` renders diagrams directly in the terminal using Unicode box drawing and block characters — including flowcharts (`flowchart TD` / `LR`), sequence diagrams, horizontal bar charts, and pie/proportion charts.

### Native Terminal Graphics & Inline SVG Previews
- Paste screenshots or diagrams directly from the clipboard with **`Ctrl+V`**.
- The agent can call **`attach_image`** to inspect local PNG, JPEG, WebP, GIF, or **SVG** files (rasterized natively in pure Rust via `resvg` — no external browser or ImageMagick needed).
- `perturn-tui` auto-detects native terminal image protocols — **Kitty Graphics APC** (Ghostty, Kitty, WezTerm), **iTerm2 OSC 1337**, and **Sixel DCS** (foot, mlterm, xterm) — with automatic `tmux`/`screen` safety and universal truecolor half-block (`▀`) fallback. Switch protocols live with `/graphics` or `PERTURN_GRAPHICS`.

### Subagent & Parallel Worktree Strip
When the agent delegates parallel work via `task` / `tasks` (up to 4 concurrent in-process Tokio subagents) or **`batch`** / **`/batch`** (up to 8 parallel isolated `git worktree` agents, labeled `wt:<label>`), live status badges appear below the composer. Press `↓` on an empty prompt and `Enter` to jump into any subagent's persisted child session, inspect its tool calls and reasoning, and press `Esc` to return.

---

## Built-in Agent Tools

All built-in tools enforce workspace path boundaries, structured `TurnMode` permissions, and bounded output truncation (saving large outputs to a temp overflow file the model can inspect incrementally).

| Tool | Read-Only | Purpose |
| --- | --- | --- |
| `read` | Yes | Read file contents with line numbers and optional offset/limit; records read state for read-before-edit safety. |
| `write` | No | Create or overwrite a file, emit a structured unified `FileDiff`, and attach post-edit LSP diagnostics. |
| `edit` | No | Surgical exact-match text replacement with read-before-edit guard, unified diff, and post-edit LSP diagnostics. |
| `apply_patch` | No | Atomic multi-file patch application (`*** Begin Patch` format supporting add, update, delete, and move across multiple files in one step) with automatic `/rewind` checkpoint snapshotting and post-edit LSP diagnostics. |
| `grep` | Yes | Fast pure-Rust workspace regex search (`ignore` + `grep-searcher`, no external `rg` binary required). |
| `glob` | Yes | Fast `.gitignore`-aware workspace file discovery by glob pattern. |
| `bash` | No | Execute shell commands in the workspace with timeout control, scrubbed env options, and OS sandbox support. |
| `lsp` | Yes | Native stdio LSP client supporting `definition`, `references`, `hover`, and `diagnostics` with lazy cached sessions. |
| `web_fetch` | Yes | SSRF-hardened HTTP(S) page/document fetcher (blocks private/loopback/link-local IPs and unsafe schemes). |
| `web_search` | Yes | Web search tool with configurable policy and clean text extraction. |
| `attach_image` | Yes | Load and resize PNG/JPEG/WebP/GIF/SVG files for multimodal LLM vision inspection and inline TUI preview. |
| `load_skill` | Yes | On-demand full body loader for any discovered `SKILL.md` skill (up to 64 KB). |
| `todo` | Yes | Track structured multi-step task lists inside the session. |
| `ask_user` | Yes | Pause and present structured selection or text input prompts to the user. |
| `task` / `tasks` | Mode-aware | Launch single or parallel in-process Tokio subagents with isolated child sessions. |
| `batch` | No | Fan out independent subtasks concurrently across isolated `git worktree` checkouts (1..=8 concurrency, inheriting all parent security/sandbox/DLP policies) with structured per-branch diff summaries and optional conflict-safe sequential auto-merge. |
| `run_background` / `task_output` / `task_stop` | No / Yes / No | Start long-running background commands (dev servers, test watchers), stream their logs, and stop them cleanly. |

### Automatic Post-Edit LSP Diagnostics
Whenever `write`, `edit`, or `apply_patch` modifies a supported source file, `perturn` automatically checks for an installed language server on `PATH` and appends up to 15 new compiler/type errors within a 2-second budget — so the agent sees and fixes type errors immediately without waiting for a full build.

Supported language servers (auto-detected by file extension):
- **Rust (`.rs`):** `rust-analyzer`
- **TypeScript / JavaScript (`.ts`, `.tsx`, `.js`, `.jsx`):** `typescript-language-server --stdio`
- **Python (`.py`):** `pyright-langserver --stdio`
- **Go (`.go`):** `gopls`

If no language server is installed for that file type, edits proceed silently with zero delay.
