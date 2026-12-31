# CLI Reference

Complete reference for installing, configuring, and running the `perturn` command-line interface across interactive, headless, CI, and JSON-RPC modes.

---

## Installation

### macOS & Linux

```bash
curl -fsSL https://raw.githubusercontent.com/Perturn/perturn-cli/main/install.sh | sh
```

- Installs to `~/.local/bin/perturn` by default (override with `PERTURN_INSTALL_DIR`).
- Verifies the archive against the release's `SHA256SUMS.txt` before extracting.
- Pin a specific version with `PERTURN_VERSION=v0.5.0`.

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/Perturn/perturn-cli/main/install.ps1 | iex
```

- Installs to `%LOCALAPPDATA%\Perturn\bin\perturn.exe` and adds it to your user `PATH`.
- Verifies SHA-256 against `SHA256SUMS.txt` before extracting.

### Homebrew (macOS & Linux)

A template Homebrew formula is included in [`packaging/homebrew/perturn.rb`](../packaging/homebrew/perturn.rb).

### Build from Source

Requires Rust 1.88+ (`edition = "2024"`):

```bash
git clone https://github.com/Perturn/perturn-cli.git
cd perturn-cli
cargo build --release -p perturn-cli
# Binary is at target/release/perturn (or target\release\perturn.exe on Windows)
```

### Shell Completions

Generate native shell completions for `bash`, `zsh`, `fish`, or `powershell`:

```bash
# Zsh (ensure ~/.zfunc is in your $fpath)
mkdir -p ~/.zfunc
perturn completions zsh > ~/.zfunc/_perturn

# Bash
perturn completions bash > ~/.local/share/bash-completion/completions/perturn

# Fish
perturn completions fish > ~/.config/fish/completions/perturn.fish
```

```powershell
# PowerShell (add to $PROFILE)
perturn completions powershell | Out-String | Invoke-Expression
```

### Self-Update

`perturn update` checks GitHub Releases, verifies the downloaded archive against `SHA256SUMS.txt`, and can atomically replace the running binary in place (with automatic `.old` backup and rollback on Windows):

```bash
perturn update --check            # Check whether a newer version exists
perturn update                    # Download and verify the latest release archive
perturn update --apply            # Download, verify SHA-256, and replace binary in place
perturn update --repo owner/repo  # Override the GitHub release repository
```

---

## Global Options

Running `perturn` with no subcommand launches the interactive terminal UI (or runs headlessly when `-p` / piped stdin is given):

```text
perturn [OPTIONS] [COMMAND]
```

| Flag | Env Var | Default | Description |
| --- | --- | --- | --- |
| `-p, --print <PROMPT>` | — | — | Run a one-shot prompt headlessly and print the final response to stdout. Also activated automatically when stdin is piped. |
| `--mode <MODE>` | — | `tui` | Execution mode: `tui` (interactive terminal UI), `repl` (line-oriented interactive shell), `print` (one-shot text output), `json` (streaming NDJSON events), `rpc` (bidirectional JSON-RPC 2.0 over stdio), or `acp` (Agent Client Protocol v1 over stdio). |
| `--theme <THEME>` | — | `dark` | TUI color theme: `dark` or `light`. |
| `--turn-mode <MODE>` | — | `agent` | Initial turn mode: `agent` (full read/write/shell), `ask` (read-only Q&A), or `plan` (read-only architectural planning). |
| `--effort <LEVEL>` | `PERTURN_EFFORT` | config default | Reasoning effort / thinking budget: `off`, `low`, `medium`, `high`, or `max`. |
| `--sandbox <MODE>` | `PERTURN_SANDBOX` | config default (`off`) | OS shell command sandbox mode: `off`, `read-only`, `workspace-write`, or `workspace-offline`. |
| `--no-redact` | — | `false` | Disable local client-side secret redaction on tool outputs for this run. |
| `-y, --yes` | — | `false` | Auto-approve all tool calls without prompting (intended for CI or sandboxed environments; fails closed if a requested sandbox backend is unavailable). |
| `-w, --worktree` | — | `false` | Run the session inside an isolated temporary `git worktree` checkout (`perturn/wt-<label>-<id>`), leaving your primary working tree untouched. |
| `--worktree-name <LABEL>` | — | — | Optional label suffix for the `--worktree` branch (`perturn/wt-<label>-<id>`). |
| `--worktree-merge` | — | `false` | Auto-merge clean changes from `--worktree` back into the primary checkout on clean exit (removes the temporary worktree on clean merge; preserves it on conflict). |
| `--max-turns <N>` | — | config default (`64`) | Maximum tool-call steps per turn (useful as a guard in headless/CI runs). |
| `--max-budget-usd <USD>` | — | unlimited | Abort a headless run if reported USD spend exceeds this cap. |
| `--output-schema <PATH>` | — | — | Path to a JSON Schema file enforcing structured JSON output in headless mode. |
| `--transcript-out <PATH>` | — | — | Write a structured JSON transcript file (directly compatible with `perturn eval --transcript`) at the end of a headless run. |
| `--resume <UUID>` | — | — | Resume an existing persisted session by UUID from `~/.perturn/sessions.db`. |
| `--provider <NAME>` | `PERTURN_PROVIDER` | `perturn` (if logged in) else `openrouter` | Override the active LLM provider (`perturn`, `openai`, `openai-chat`, `anthropic`, `gemini`, `openrouter`, `ollama`, or any custom `[providers.<name>]`). |
| `--model <ID>` | `PERTURN_MODEL` | provider default | Override the active model identifier (e.g., `auto`, `claude-sonnet-4-20250514`, `gpt-5`, `gemini-2.5-pro`). |
| `--cwd <DIR>` | — | current directory | Working directory for workspace tools, rules, skills, and git operations. |
| `--tools <LIST>` | — | all tools | Comma-separated allowlist of built-in tool names to expose (e.g. `web_search,web_fetch`). |
| `--no-mcp` | — | `false` | Disable MCP servers and RPC plugin processes for this session (declarative plugin hooks such as `security-guard` remain active). |

---

## Subcommands

### Authentication & Team Connection

#### `perturn login`
Sign in to a Perturn team via browser device authorization. Credentials are stored in the OS credential store (Windows DPAPI, macOS Keychain, or Linux Secret Service).

```bash
perturn login
perturn login --url https://team.example.com --device "work-laptop"
perturn login --no-browser       # Print sign-in URL and code instead of opening a browser
perturn login --json             # Emit NDJSON progress events (authorize, connected, error)
```

#### `perturn connect`
Connect headlessly using a one-time `amrs_` setup token, a direct `amrt_` access key, or browser sign-in:

```bash
perturn connect --url https://app.perturn.ai --setup-token <amrs_token>
perturn connect --url https://app.perturn.ai --key <amrt_key>
```

#### `perturn refresh`
Rotate the machine's short-lived access key using its single-use refresh token (coordinated across processes via `~/.perturn/refresh.lock`):

```bash
perturn refresh          # Refresh if within 24h of expiry
perturn refresh --force  # Force immediate key rotation
```

#### `perturn token`
Print the currently valid Perturn access key to stdout (proactively refreshing if due unless `--no-refresh` is set):

```bash
perturn token
perturn token --no-refresh
```

#### `perturn logout`
Remove local Perturn team connection state (`remote.json`) and scrub associated OS credential store entries:

```bash
perturn logout
```

---

### Discovery, Diagnostics & Configuration

#### `perturn doctor`
Inspect your local environment, `~/.perturn` paths, OS credential store backend, global/project `config.toml`, active provider/model, provider API key status, and Perturn team connection health:

```bash
perturn doctor
```

#### `perturn models`
List available models for the active provider. When connected to Perturn, merges live `/v1/models` with the full team catalog:

```bash
perturn models
perturn models --filter "claude sonnet"   # Case-insensitive multi-token substring match
perturn models --json                     # Machine-readable JSON ({provider, active, total, models})
```

#### `perturn config`
Inspect or initialize `~/.perturn/config.toml`:

```bash
perturn config path          # Print resolved global and project config paths
perturn config init          # Write a starter ~/.perturn/config.toml
perturn config init --force  # Overwrite existing config.toml
perturn config show          # Print the effective merged configuration as TOML
```

---

### Sessions

Persisted in SQLite WAL mode at `~/.perturn/sessions.db` with `0700`/`0600` private permissions.

```bash
perturn sessions list                   # List the 20 most recent sessions
perturn sessions list --limit 50        # Show more sessions
perturn sessions delete <UUID>          # Delete a session by UUID
perturn sessions import-legacy [PATH]   # Read-only import of legacy JSONL sessions
```

To resume any listed session directly:

```bash
perturn --resume <UUID>
```

---

### MCP Servers (`perturn mcp`)

See [MCP Servers & Plugins](mcp-and-plugins.md) for a full guide. Quick command summary:

```bash
perturn mcp list                                                         # List servers, proxy state & status
perturn mcp add fs --command npx --arg -y --arg @modelcontextprotocol/server-filesystem --arg .
perturn mcp add docs --url https://mcp.example.com --auth oauth          # Add Streamable HTTP + OAuth 2.1
perturn mcp add api --url https://mcp.example.com --auth bearer --project # Save to .perturn/mcp.json
perturn mcp auth docs                                                    # Run OAuth 2.1 browser flow
perturn mcp auth api --token <secret>                                    # Save bearer token in OS keychain
perturn mcp test docs                                                    # Connect & show sanitized tools + SHA-256 pins
perturn mcp tools [SERVER]                                               # List tools, pins, and policies
perturn mcp approve mcp__docs__search --policy allow                     # Set policy: allow | ask | deny
perturn mcp approve docs --policy ask                                    # Set policy for all tools on a server
perturn mcp proxy status|on|off                                          # Inspect or toggle Perturn MCP Proxy
perturn mcp trust                                                        # Trust workspace .perturn/mcp.json
perturn mcp remove docs [--project]                                      # Remove server & scrub stored creds
```

---

### Plugins (`perturn plugin`)

See [MCP Servers & Plugins](mcp-and-plugins.md) for authoring details. Quick command summary:

```bash
perturn plugin list                                          # List installed plugins & SHA-256 pin status
perturn plugin install official:git-workflow                 # Install built-in official pack
perturn plugin install official:security-guard
perturn plugin install github:owner/repo@v1.0.0              # Install from GitHub (HTTPS)
perturn plugin install ./path/to/local-plugin                # Install from local directory
perturn plugin create my-plugin --template declarative       # Scaffold: declarative | hook | mcp | rpc
perturn plugin enable <id>                                   # Enable a plugin
perturn plugin disable <id>                                  # Disable without removing
perturn plugin approve <id>                                  # Approve & re-pin after reviewing drift
perturn plugin secret <id> <KEY> <VALUE>                     # Store scoped secret in OS keychain
perturn plugin remove <id>                                   # Remove user plugin & scrub secrets
```

---

### Git Worktrees (`perturn worktree`)

Manage isolated `perturn/wt-*` git worktrees created by `-w`/`--worktree`, `perturn batch`, or `/batch`:

```bash
perturn worktree list                        # List all git worktrees (highlighting perturn/wt-* branches)
perturn worktree create [LABEL]              # Create a new isolated perturn/wt-<label>-<id> worktree from HEAD
perturn worktree diff <NAME-OR-BRANCH>       # Print full unified diff including newly created untracked files
perturn worktree merge <NAME> [--remove]     # Safely merge commits/changes into the primary checkout
perturn worktree remove <NAME-OR-BRANCH>     # Remove a temporary worktree and delete its branch (refuses primary checkout)
perturn worktree prune [--all]               # Prune clean perturn/wt-* worktrees (or all with --all)
```

---

### Parallel Worktree Fan-Out (`perturn batch`)

Execute independent tasks concurrently inside isolated `git worktree` checkouts (1..=8 parallel workers), inheriting all parent approval, permission, sandbox, and DLP rules:

```bash
# Let the planner decompose a goal into parallel non-overlapping worktree subtasks
perturn batch "add unit tests for auth, tools, and tui crates" --concurrency 4

# Or supply an explicit JSON/TOML task manifest
perturn batch --tasks-file tasks.toml -j 4 --merge
perturn batch --tasks-file tasks.json --keep-unchanged
```

Example `tasks.toml`:

```toml
[[tasks]]
label = "auth-tests"
prompt = "Add unit tests covering DPAPI error paths in crates/perturn-auth"
max_steps = 24

[[tasks]]
label = "tools-tests"
prompt = "Add symlink traversal regression tests in crates/perturn-tools"
```

Use `--merge` to sequentially merge clean worktree results back into the primary checkout (conflicting worktrees are preserved intact so you can inspect them with `perturn worktree diff`).

---

### Agent Client Protocol Server (`perturn acp`)

Run `perturn` as a native **ACP v1** stdio server for **Zed**, **JetBrains IDEs**, **Neovim**, and **Emacs** (equivalent to `perturn --mode acp`):

```bash
perturn acp
perturn acp --sandbox workspace-write --effort medium
```

See [JSON-RPC v2, Extension Host & ACP Protocol](protocol.md#agent-client-protocol-perturn-acp) for supported ACP methods and editor wiring.

---

### Workspace Trust (`perturn trust`)

Project-local executable configs (`.perturn/mcp.json`, `.perturn/hooks.toml`, `.perturn/plugins/`) are blocked until explicitly trusted and SHA-256 pinned in `~/.perturn/trusted-workspaces.json`:

```bash
perturn trust           # Trust and pin executable configs in the current workspace
perturn trust --status  # Inspect trust and drift state without modifying anything
perturn trust --revoke  # Revoke trust for the current workspace
```

---

### Deterministic Evaluation (`perturn eval`)

Run deterministic assertions against recorded agent transcripts (`.json` or `.toml` eval suites):

```bash
perturn eval suite.toml --transcript run.json
```

A transcript JSON file is an array of entries matching `[{ "assistant_text": "...", "called_tools": ["read", "edit"], "turns": 3, "cost_usd": 0.02 }]`. Eval suites can assert substring presence/absence, required/forbidden tool calls, max turns, and max USD cost, exiting non-zero on failure for CI gating.

---

## Headless, Scripting & CI Usage

### One-Shot Print & Piped Input

```bash
# Direct prompt
perturn -p "Explain the error handling strategy in crates/perturn-core"

# Pipe diff or logs into stdin
git diff main | perturn -p "Review this diff for bugs or regressions"

# Read-only Q&A mode (cannot edit files or run shell commands)
perturn --turn-mode ask -p "Where is workspace trust verified?"
```

### Streaming NDJSON (`--mode json`)

Emits one JSON event per line as the turn progresses (`turn.started`, `thinking.delta`, `message.delta`, `tool.started`, `tool.finished`, `model.resolved`, `context.usage`, `turn.settled`, and a final `run.completed` summary carrying `session_id`, `assistant_text`, `called_tools`, `usage`, `cost_usd`, `turns`, and `aborted`), making it easy to parse with `jq` or feed into CI runners:

```bash
perturn --mode json --yes --max-turns 10 --max-budget-usd 0.50 \
  --transcript-out run.json \
  -p "Run cargo test and fix any failing unit test"
perturn eval suite.toml --transcript run.json
```

### Structured JSON Output (`--output-schema`)

Constrain the final headless response to conform to a JSON Schema file:

```bash
perturn -p "Audit Cargo.toml dependencies" \
  --turn-mode ask \
  --output-schema schemas/audit-report.json
```

### Isolated Git Worktrees & OS Sandboxing (`--worktree`, `--sandbox`)

Run an autonomous edit task inside a named temporary `git worktree` with OS-level command containment so your current branch stays untouched:

```bash
# Keep the worktree branch for manual review via `perturn worktree diff`
perturn -w --worktree-name refactor-errors --sandbox workspace-offline --yes \
  -p "Refactor parser errors to thiserror and verify cargo test --offline passes"

# Or auto-merge clean changes back into the primary checkout on success
perturn -w --worktree-name fix-lints --worktree-merge -p "Fix clippy warnings and run tests"
```

Note: combining `--yes` with a restrictive `--sandbox` mode (`read-only`, `workspace-write`, `workspace-offline`) fails closed if the OS sandbox backend (`bwrap` on Linux, `sandbox-exec` on macOS) is unavailable, preventing silent unsandboxed auto-execution.

### OpenTelemetry Tracing (OTLP)

`perturn-cli` exports standard OTLP/HTTP JSON spans (`resourceSpans -> scopeSpans -> spans`) covering turns, LLM steps, tool calls, and subagents whenever `OTEL_EXPORTER_OTLP_ENDPOINT` is set (zero-overhead no-op when unset):

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:4318"
export OTEL_SERVICE_NAME="perturn-ci"
perturn -p "Summarize recent commits"
```

---

## Environment Variables

| Variable | Purpose |
| --- | --- |
| `PERTURN_HOME` | Override data/config home directory (defaults to `~/.perturn`). |
| `PERTURN_PROVIDER` | Default LLM provider override (equivalent to `--provider`). |
| `PERTURN_MODEL` | Default model override (equivalent to `--model`). |
| `PERTURN_EFFORT` | Default reasoning effort override (`off\|low\|medium\|high\|max`). |
| `PERTURN_SANDBOX` | Default OS shell sandbox mode (`off\|read-only\|workspace-write\|workspace-offline`). |
| `PERTURN_GRAPHICS` | Override terminal inline image protocol (`auto\|kitty\|iterm2\|sixel\|half-block`). |
| `PERTURN_CHAT` | When set to a non-empty value, enables lightweight chat mode (disabling workspace plugin hooks/rules and coding tool prompts). |
| `PERTURN_AUTOMATION` | When set to a non-empty value, runs non-interactively in headless automation mode without launching the TUI. |
| `OPENROUTER_API_KEY` | API key for the built-in `openrouter` provider. |
| `ANTHROPIC_API_KEY` | API key for the built-in `anthropic` provider. |
| `OPENAI_API_KEY` | API key for the built-in `openai` and `openai-chat` providers. |
| `GEMINI_API_KEY` | API key for the built-in `gemini` provider. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Base URL for best-effort OTLP/HTTP JSON trace export (`<url>/v1/traces`). |
| `OTEL_SERVICE_NAME` | Service name attached to OTLP resource attributes (default: `perturn-cli`). |
| `VISUAL` / `EDITOR` | External editor launched by `Ctrl+G` in the TUI composer. |
