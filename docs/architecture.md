# Perturn CLI Architecture

`perturn-cli` is a modular, MIT-licensed 10-crate Rust workspace designed to operate both as a standalone multi-provider CLI coding agent and as the native headless RPC engine (`perturn --mode rpc`) inside Perturn's desktop, mobile, and IDE ecosystem.

## High-Level Crate Graph

```mermaid
flowchart TD
    CLI["perturn-cli<br/>(clap CLI, login/models/doctor/mcp/plugin/trust/eval/update)"]
    TUI["perturn-tui<br/>(ratatui TUI, graphs, SVG/PNG preview, selection, modals)"]
    CORE["perturn-core<br/>(agent loop, checkpoints, permissions, memory, worktrees, OTLP, RPC v2)"]
    PLUG["perturn-plugins<br/>(plugin.toml, Claude Code compat, hooks, RPC plugins, GitHub install)"]
    MCP["perturn-mcp<br/>(stdio & Streamable HTTP/SSE, Perturn Proxy, OAuth 2.1, TOFU pins)"]
    TOOLS["perturn-tools<br/>(fs/search/edit/bash/images/background/LSP/web/sandbox)"]
    LLM["perturn-llm<br/>(4 native wire adapters, policy gate, /v1/models + /v1/router/catalog)"]
    SESS["perturn-session<br/>(SQLite WAL store, branching, legacy pi importer)"]
    AUTH["perturn-auth<br/>(remote.json, OS keychain/DPAPI, refresh.lock, workspace trust)"]
    PROTO["perturn-protocol<br/>(wire types, TurnMode, AgentEvent, JSON-RPC v2)"]

    CLI --> TUI
    CLI --> CORE
    CLI --> AUTH
    CLI --> MCP
    CLI --> PLUG
    TUI --> CORE
    TUI --> TOOLS
    TUI --> SESS
    TUI --> MCP
    TUI --> PLUG
    TUI --> PROTO
    CORE --> LLM
    CORE --> TOOLS
    CORE --> SESS
    CORE --> PROTO
    PLUG --> CORE
    PLUG --> AUTH
    PLUG --> TOOLS
    PLUG --> PROTO
    MCP --> AUTH
    MCP --> TOOLS
    LLM --> PROTO
    TOOLS --> PROTO
    SESS --> PROTO
```

## Design Principles

1. **Zero `unsafe` workspace-wide:** `unsafe_code = "deny"` across all 10 crates. Platform credential storage uses safe wrappers (Windows DPAPI with volatile plaintext zero-wipe, macOS Keychain, Linux Secret Service).
2. **Strict permissive dependency policy:** Enforced in CI via `deny.toml` (MIT / Apache-2.0 / BSD / ISC / Zlib / Unicode-3.0).
3. **Pure-Rust native primitives:**
   - Search via `ignore` + `grep-searcher` + `grep-regex` (ripgrep core libraries, no external binary required).
   - Diffing via `similar` with read-before-edit guards and structured `FileDiff` objects.
   - Image & SVG support via `image` + `resvg` (MIT/Apache-2.0) with truecolor half-block (`▀`) inline terminal previews and `Ctrl+V` clipboard paste.
   - Persistence via bundled `rusqlite` in WAL mode (`~/.perturn/sessions.db`, `0700`/`0600` private permissions).
4. **First-class typed `TurnMode`:** `Agent`, `Ask` (read-only), `Plan` (read-only architectural planning), and `Edit { allowed_files }` are enforced at both schema generation time and tool execution time — never via prompt-prefix heuristics.
5. **Defense-in-depth & workspace trust:**
   - Project-local executable configs (`.perturn/mcp.json`, `.perturn/hooks.toml`, `.perturn/plugins/`) are gated behind SHA-256 digest pins in `~/.perturn/trusted-workspaces.json` (`perturn trust`).
   - Project `config.toml` cannot escalate `approval_policy` to `FullAuto` or inject `permissions.allow`.
   - Subprocesses (stdio MCP servers, plugin hooks, git plugin clones) run with scrubbed environments and SSRF/scheme guards.
6. **Fail-closed enterprise policy:** When connected to a Perturn Team server, `GET /me/harness` returns the allowed provider list and budgets; disallowed providers are blocked in `perturn-llm` before any network I/O occurs.
7. **Deterministic testability:**
   - LLM streaming, agent loops, checkpoints, permissions, memory, worktrees, plugins, MCP, and RPC v2 are tested offline against in-process mocks and temp workspaces.
   - TUI layouts, themes, animations, popups, modals, scrolling, drag selection, graphs, and SVG inline previews are tested over `ratatui::backend::TestBackend`.

## Runtime Lifecycle

1. **Startup:** `perturn-cli` loads `~/.perturn/config.toml` + `<workspace>/.perturn/config.toml` (with security clamps) + env overrides, checks `~/.perturn/remote.json` for a Perturn Team connection (defaulting to `perturn/auto` when connected), verifies workspace trust pins, and initializes SQLite (`~/.perturn/sessions.db`), persistent memory, rules/skills (`AGENTS.md`, `CLAUDE.md`, `.perturn/rules/*.md`, `SKILL.md`), trusted plugins, and MCP servers (including the native Perturn MCP Proxy at `<team_url>/mcp`).
2. **Turn Execution (`AgentSession`):**
   - Captures an automatic pre-turn checkpoint so `/rewind` can restore workspace files cleanly.
   - Runs `before_turn` hooks (local Rust plugins, shell/RPC plugins, or remote JSON-RPC host hooks).
   - Auto-compacts older messages when context utilization crosses 85% and persists checkpoints to the `compactions` table.
   - Streams LLM deltas (`ThinkingDelta`, `MessageDelta`, `ResponseMeta`, `Usage`) and dispatches read-only tool calls concurrently while serializing mutating / approval-gated calls under granular permission rules.
   - Injects mid-turn steer messages between tool rounds without aborting active work.
   - Supports in-process Tokio subagents (`task` / parallel `tasks`, bounded semaphore of 4) persisted as inspectable `subagent:<uuid>` child sessions.
3. **Extension Host & IPC (`--mode rpc`):**
   - Bidirectional newline-delimited JSON-RPC 2.0 over stdio (`PROTOCOL_VERSION = "2.0"`).
   - Supports `initialize`, `turn.start` / `steer` / `follow_up` / `abort`, `session.state` / `messages` / `list` / `new` / `switch` / `fork` / `compact`, `model.set` / `model.list`, `commands.list`, and `ui.respond`.
   - Host processes can register custom tools (`host.register_tools`), commands (`host.register_commands`), and lifecycle hooks (`host.register_hooks`) cleanly over reverse RPC (`host.invoke_tool`, `host.invoke_hook`). See [protocol.md](protocol.md).
