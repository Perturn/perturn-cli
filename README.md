# Perturn CLI

[![Release](https://github.com/Perturn/perturn-cli/actions/workflows/release.yml/badge.svg)](https://github.com/Perturn/perturn-cli/actions/workflows/release.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

An open-source, high-performance CLI AI coding agent written in Rust for [Perturn](https://perturn.ai) and standalone multi-provider development.

## Highlights

- **Single native binary (`perturn`):** ~15 MB stripped binary, sub-20 ms cold start, zero Node/Bun/Python runtime dependencies.
- **4 native streaming wire protocols:**
  - **OpenAI Chat Completions** (Perturn Smart Router, OpenRouter, OpenAI Chat, Ollama, vLLM, DeepSeek, Groq)
  - **Anthropic Messages** (explicit `cache_control` prompt caching + signed extended thinking)
  - **OpenAI Responses** (structured reasoning item persistence)
  - **Google Gemini Native** (`thoughtSignature` round-tripping + multimodal tool results)
- **Full subscription model catalog:** Live discovery merging `/v1/models` and Perturn `/v1/router/catalog` (`perturn models [--filter] [--json]`, inline `/model <query>` multi-token substring autocomplete, and scrollable `/model` picker modal).
- **Rich interactive terminal UI (`perturn-tui`):**
  - Animated Perturn Interlock ASCII logo, dark & light themes (`/theme`), live router-chosen model & tier in the footer (`perturn/auto → <model> [tier]`).
  - Streaming Markdown with `syntect` syntax highlighting, native Unicode flowcharts/sequence/bar/pie graphs, inline truecolor half-block (`▀`) image previews (PNG, JPEG, WebP, GIF, and rasterized SVG via `resvg`), and `Ctrl+V` clipboard image paste.
  - Native mouse drag-to-select + clipboard copy (OSC 52 + OS clipboard), collapsible thinking (`Ctrl+T`), collapsible tool diff cards (`Ctrl+O`), `$EDITOR` composition (`Ctrl+G`), interactive subagent strip (`↓` + `Enter`), `/diff` working-tree viewer, `/router` cost/savings dashboard, `@file` picker, and `!cmd` inline shell escape.
- **MCP & Perturn MCP Gateway Proxy (`perturn-mcp`):**
  - Native stdio and Streamable HTTP/SSE transports, MCP 2025-06-18 OAuth 2.1 PKCE browser flow, OS-keychain bearer tokens, TOFU SHA-256 tool pinning, per-tool `Allow / Ask / Deny` policies, and first-class **Perturn MCP Proxy** (`<team_url>/mcp`) support via `/mcp` and `perturn mcp`.
- **Plugin ecosystem (`perturn-plugins`):**
  - Native `plugin.toml` plugins + **Claude Code plugin compatibility** (`.claude-plugin/plugin.json`, `commands/*.md`, `agents/*.md`, `skills/*/SKILL.md`, `rules/*.md`, `hooks/hooks.json`), stdio JSON-RPC plugins, 6 official built-in plugins (`git-workflow`, `code-quality`, `security-guard`, `perturn-team`, `rust-dev`, `test-engineer`), and safe HTTPS/GitHub installs (`perturn plugin install github:owner/repo[@ref]`).
- **Hardened agent harness (`perturn-core` & `perturn-tools`):**
  - First-class typed `TurnMode` (`agent`, `ask`, `plan`, `edit`), granular glob permission rules, atomic multi-file `apply_patch`, automatic post-edit LSP diagnostics (Rust, TypeScript/JS, Python, Go), automatic pre-turn checkpoints & `/rewind`, isolated `--worktree` git checkouts, background `/tasks`, persistent `/memory`, SSRF-hardened web fetch/search, and OS-level subprocess sandboxing.
  - Open rules & skills discovery (`AGENTS.md`, `CLAUDE.md`, path-scoped `.perturn/rules/*.md`, lazy monorepo subdirectory rules, and portable `SKILL.md` packs across `~/.agents/skills`, `~/.claude/skills`, and `~/.perturn/skills` with `load_skill` + `/<skill>`).
  - Customizable client-side secret redactor (`[dlp]` in `config.toml`) guarding tool outputs before LLM egress (deferring to Perturn Edge DLP by default when connected to Perturn).
  - Reasoning effort controls (`off|low|medium|high|max` via `--effort`, `/effort`, or `Shift+Tab`) mapped natively across all 4 wire protocols.
  - SQLite WAL session store (`~/.perturn/sessions.db`) with `/fork`, `/export`, auto-compaction checkpoints (`fast_model`), and legacy `pi` JSONL import (`perturn sessions import-legacy`).
  - Security-first storage: OS credential stores (Windows DPAPI with volatile zero-wipe / macOS Keychain / Linux Secret Service), `0700`/`0600` private permissions, scrubbed subprocess environments, and SHA-256 workspace trust pins (`perturn trust`).
- **Bidirectional JSON-RPC v2 (`--mode rpc`) & Agent Client Protocol (`perturn acp`):** Versioned Extension Host protocol (`2.0`) for Perturn Desktop/Mobile plus a native **ACP v1** stdio server for Zed, JetBrains IDEs, Neovim, and Emacs (with slash-command & skill advertisement, `session/list`, structured diffs, and live plan/worktree progress).
- **OS command sandboxing (`--sandbox`, `/sandbox`):** Explicit `off` / `read-only` / `workspace-write` / `workspace-offline` isolation via Linux `bwrap`, macOS Seatbelt (`sandbox-exec`), and native Windows Win32 Job Objects (process-tree `KILL_ON_JOB_CLOSE`, active-process cap, full UI/clipboard restrictions, Restricted PowerShell policy) + comprehensive secret env scrubbing.
- **Expanded hook lifecycle & custom statusline:** `session_start`, `pre_compact`, `post_compact`, `on_stop`, and `subagent_stop` hooks (native + Claude Code `hooks.json` compatible) plus a global `statusline_command` footer hook.
- **Parallel worktree fan-out (`/batch`) & full worktree management (`perturn worktree`, `/worktree`):** Fan out independent subtasks across isolated `git worktree` agents concurrently with live subagents-strip progress and conflict-safe merge-back, plus first-class `list`/`create`/`diff`/`merge`/`remove`/`prune` worktree management and `-w`/`--worktree [--worktree-name] [--worktree-merge]`.
- **Native terminal graphics (`/graphics`):** Auto-detected Kitty Graphics APC, iTerm2 OSC 1337, and Sixel DCS inline image rendering (for Ghostty, Kitty, WezTerm, iTerm2, foot) with automatic `tmux`/`screen` safety and universal truecolor half-block (`▀`) fallback.
- **CI, telemetry & self-update:** Streaming NDJSON (`--mode json`), `--max-turns`, `--max-budget-usd`, `--output-schema`, `--transcript-out`, `Retry-After` jittered backoff, OTLP traces, deterministic `perturn eval`, and SHA-256 verified `perturn update`.
- **MIT licensed:** `unsafe_code = "deny"` across all 10 crates (with two small audited `#[cfg(windows)]` Win32 FFI modules for DPAPI and Job Objects) and strict permissive license checking via `deny.toml`.

## Installation

### macOS & Linux
```bash
curl -fsSL https://raw.githubusercontent.com/Perturn/perturn-cli/main/install.sh | sh
```

### Windows (PowerShell)
```powershell
irm https://raw.githubusercontent.com/Perturn/perturn-cli/main/install.ps1 | iex
```

### Shell Completions & Self-Update
```bash
# Generate completions for bash, zsh, fish, or powershell
perturn completions zsh > ~/.zfunc/_perturn

# Check for or apply a SHA-256 verified update in place
perturn update --check
perturn update --apply
```

## Quick Start

### Connect to Perturn Team / Smart Router
```bash
perturn login
perturn doctor
perturn models --filter "claude sonnet"
perturn
```

### Use Standalone with Any Provider (BYOK / Local)
```bash
export OPENROUTER_API_KEY="sk-or-..."
perturn

# Or Anthropic / OpenAI / Gemini / Ollama:
perturn --provider anthropic --model claude-sonnet-4-20250514
perturn --provider openai --model gpt-5
perturn --provider gemini --model gemini-2.5-pro
perturn --provider ollama --model qwen2.5-coder:32b
```

### Headless, Automation & RPC Modes
```bash
# One-shot print mode (or piped stdin)
perturn -p "summarize the workspace structure"
echo "list all crates" | perturn --max-turns 2 --max-budget-usd 0.10

# Streaming NDJSON event stream for scripts & CI
perturn --mode json -p "run cargo test and report failures"

# Isolated temporary git worktree (named, optional auto-merge on clean exit)
perturn -w --worktree-name refactor-errors --worktree-merge -p "refactor error handling and run tests"

# Parallel worktree fan-out & worktree lifecycle management
perturn batch "add unit tests to auth, tools, and tui crates" --concurrency 4
perturn batch --tasks-file tasks.toml --merge
perturn worktree list
perturn worktree diff <branch>
perturn worktree merge <branch> --remove
perturn worktree prune

# Bidirectional JSON-RPC v2 + Extension Host over stdio
perturn --mode rpc

# Agent Client Protocol (ACP) v1 stdio server (Zed, JetBrains, Neovim, Emacs)
perturn acp

# OS-sandboxed autonomous run
perturn --sandbox workspace-offline -p "run cargo test --offline"
```

### MCP, Plugins, Trust & Evaluation
```bash
# MCP servers & Perturn MCP Proxy
perturn mcp list
perturn mcp tools perturn
perturn mcp add my-server --url https://mcp.example.com

# Plugins (official, GitHub, HTTPS, or local path)
perturn plugin install official:security-guard
perturn plugin install github:owner/my-perturn-plugin@v1.0.0
perturn plugin list

# Workspace trust, evals & updates
perturn trust --status
perturn eval suite.toml --transcript run.json
perturn update --check
```

## TUI Shortcuts & Slash Commands

| Shortcut / Command | Action |
| --- | --- |
| `Enter` / `Shift+Enter` | Submit prompt (or queue follow-up while working) / insert newline |
| `Ctrl+Enter` / `Alt+Enter` | Steer an actively running turn mid-flight |
| `Shift+Tab` / `/effort` | Cycle or set reasoning effort (`off\|low\|medium\|high\|max`) |
| Mouse drag / `Ctrl+C` | Select text and copy to clipboard |
| `Ctrl+V` / `Ctrl+G` | Paste clipboard image / open `$EDITOR` |
| `Ctrl+T` / `Ctrl+O` | Toggle thinking blocks / tool diffs & images |
| `↓` (empty prompt) + `Enter` | Focus subagents strip and inspect a subagent session |
| `/model` / `/model <query>` | Open scrollable model picker or substring autocomplete |
| `/init` / `/review [ref]` | Bootstrap `AGENTS.md` / review uncommitted or branch diff |
| `/batch <goal>` / `/worktree [...]` | Fan out parallel isolated git worktree agents / manage worktrees (`list\|create\|diff\|merge\|remove\|prune`) |
| `/fork` / `/export [file]` | Fork current SQLite session / export transcript to Markdown |
| `/plan` / `/mode agent\|ask\|plan\|edit` | Toggle read-only Plan Mode or switch execution mode |
| `/sandbox [mode]` / `/graphics [proto]` | Cycle/set OS sandbox (`off\|read-only\|workspace-write\|workspace-offline`) or terminal graphics (`auto\|kitty\|iterm2\|sixel\|half-block`) |
| `/mcp` / `/plugins` / `/<skill>` | Manage MCP servers, plugins, or invoke any discovered `SKILL.md` |
| `/diff` / `/rewind` | Inspect working-tree diffs or rewind to a pre-turn checkpoint |
| `/memory` / `/tasks` / `/router` | Manage persistent memory, background tasks, or router metrics |
| `/theme [dark\|light]` | Toggle or set color theme |
| `/cost` / `/context` / `/compact` | Show spend/tokens, prompt anatomy, or compact history |
| `/new`, `/resume`, `/sessions` | Start, pick, or list persisted sessions |
| `@<path>` / `!<cmd>` | Fuzzy workspace file reference / local shell escape |

## Workspace Layout (10 Crates)

| Crate | Responsibility |
| --- | --- |
| `perturn-protocol` | Versioned JSON-RPC v2 frames, events, turn modes, structured approvals, extension host protocol |
| `perturn-auth` | Perturn `remote.json`, OS credential store interop (DPAPI / Keychain / Secret Service), `refresh.lock`, workspace trust pins |
| `perturn-llm` | Canonical streaming trait, 4 native wire adapters, fail-closed policy gate, `/v1/models` + `/v1/router/catalog` discovery |
| `perturn-session` | SQLite WAL session store with branching, pagination, compaction, and legacy `pi` importer |
| `perturn-tools` | Native coding tools (`read`, `write`, `edit`, `apply_patch`, `grep`, `glob`, `bash`, `todo`, `ask_user`, `attach_image`, `load_skill`), background tasks, LSP, web tools, OS sandbox |
| `perturn-mcp` | MCP client (stdio & Streamable HTTP/SSE), Perturn MCP Proxy, OAuth 2.1 PKCE, schema sanitization & TOFU pinning |
| `perturn-plugins` | Plugin loader (`plugin.toml` + Claude Code compat), scrubbed-env lifecycle hooks, stdio JSON-RPC plugins, official plugins, safe GitHub installer |
| `perturn-core` | Agent loop, checkpoints/rewind, permissions, memory, worktrees & parallel `batch`, OTLP/eval, Tokio subagents, compaction, ACP v1 & RPC v2 server |
| `perturn-tui` | Interactive `ratatui` TUI with graphs, native Kitty/iTerm2/Sixel & half-block SVG/PNG rendering, drag selection, `/diff`, `/router`, `/mcp`, `/plugins`, `/model`, `/batch`, `/worktree` |
| `perturn-cli` | `perturn` binary: TUI, REPL, print (`-p`), streaming JSON, `--mode rpc`, `acp`, `worktree`, `batch`, `login`, `models`, `doctor`, `mcp`, `plugin`, `trust`, `eval`, `update`, `sessions`, `completions` |

## Documentation

| Guide | What It Covers |
| --- | --- |
| [CLI Reference](docs/cli-reference.md) | Installation, shell completions, self-update, every flag & subcommand (`worktree`, `batch`, `acp`, `mcp`, `plugin`, `trust`, `eval`), OS sandboxing, headless/CI recipes, OTLP tracing, and env vars |
| [Interactive TUI, Workflows & Tools](docs/tui-and-workflows.md) | All keyboard shortcuts, slash commands (`/batch`, `/worktree`, `/sandbox`, `/graphics`, `/init`, `/review`, `/fork`, `/export`, `/effort`), follow-up queue & mid-turn steering, `@file`, `!shell`, Unicode graphs, native terminal graphics & SVG previews, subagents, built-in tools & auto-LSP diagnostics |
| [Configuration, Skills, Rules & Security](docs/configuration-and-security.md) | `config.toml`, granular permissions, OS command sandboxing (`--sandbox`), global `statusline_command`, project security clamps, `AGENTS.md`/`CLAUDE.md`/monorepo rules, open `SKILL.md` packs, customizable `[dlp]` secret redactor, and `perturn trust` |
| [MCP Servers & Plugins](docs/mcp-and-plugins.md) | Stdio & Streamable HTTP/SSE MCP servers, OAuth 2.1 PKCE, TOFU tool pinning, Perturn MCP Proxy, official plugin packs, Claude Code plugin & `hooks.json` compatibility, all 9 lifecycle hooks, and authoring custom plugins |
| [Providers, Routing & Auth](docs/providers.md) | All 4 native wire protocols, reasoning effort mapping, built-in & custom providers, and Perturn team login |
| [JSON-RPC v2, Extension Host & ACP Protocol](docs/protocol.md) | Bidirectional `--mode rpc` framing, session/model/turn methods, streaming notifications, reverse Extension Host tools & hooks, and Agent Client Protocol (`perturn acp`) for Zed, JetBrains, Neovim & Emacs |
| [Architecture Overview](docs/architecture.md) | 10-crate workspace graph, design principles, and runtime lifecycle |
| [Performance Benchmarks](docs/benchmarks.md) | Binary size, cold-start latency, and local reproduction commands |

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p perturn-cli
```

## License

MIT — see [LICENSE](LICENSE).
