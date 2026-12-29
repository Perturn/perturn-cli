# MCP Servers, Perturn MCP Proxy & Plugins

Extend `perturn-cli` with external Model Context Protocol (MCP) tool servers and declarative, hook-based, or JSON-RPC plugins — including built-in compatibility with Claude Code plugins.

---

## Model Context Protocol (MCP)

`perturn-mcp` supports both **stdio** and **Streamable HTTP/SSE** MCP servers, with security-first defaults:

- **Namespace isolation:** Every MCP tool is namespaced as `mcp__<server>__<tool>` and can never shadow built-in tools.
- **Schema sanitization & TOFU SHA-256 pinning:** Tool names, descriptions, and JSON schemas are sanitized and hashed on first connection. If a server silently alters a tool's definition later (rug-pull / prompt-injection drift), execution is paused until you inspect and re-approve it.
- **Per-tool policies:** Every MCP tool can be configured as `allow`, `ask` (default), or `deny`.
- **OAuth 2.1 PKCE + OS Keychain:** HTTP servers supporting MCP 2025-06-18 OAuth 2.1 authenticate through your browser and store tokens encrypted in the OS credential store.

### Adding & Managing MCP Servers

#### Stdio Server (Global)
```bash
perturn mcp add filesystem \
  --command npx \
  --arg -y \
  --arg @modelcontextprotocol/server-filesystem \
  --arg .
```

#### Streamable HTTP Server with OAuth 2.1 PKCE
```bash
perturn mcp add linear --url https://mcp.linear.app/sse --auth oauth
perturn mcp auth linear
```

#### Streamable HTTP Server with Bearer Token (OS Keychain)
```bash
perturn mcp add internal-api --url https://mcp.internal.example.com --auth bearer
perturn mcp auth internal-api --token "your-secret-token"
```

#### Project-Scoped MCP Server (`.perturn/mcp.json`)
Add `--project` to store a server definition inside the repository's `.perturn/mcp.json` so teammates can share it. Teammates must run `perturn trust` (or `perturn mcp trust`) once to pin and activate project-local servers:

```bash
perturn mcp add repo-docs --url https://docs-mcp.example.com --project
perturn trust
```

#### Inspecting, Testing & Approving Tools
```bash
perturn mcp list                                         # View all servers & connection health
perturn mcp test linear                                  # Connect and print sanitized tools + SHA-256 pins
perturn mcp tools linear                                 # List discovered tools and policies
perturn mcp approve mcp__linear__list_issues --policy allow
perturn mcp approve linear --policy ask                  # Apply to every tool on the server
perturn mcp remove linear                                # Remove server & scrub stored tokens
```

Inside the interactive TUI, run **`/mcp`** to open the interactive MCP Manager modal (toggle the Perturn MCP Proxy, inspect tool pins, cycle `Allow / Ask / Deny`, or kick off OAuth).

### Perturn MCP Gateway Proxy

When signed in to a Perturn Team server (`perturn login`), `perturn` supports your team's native **Perturn MCP Proxy** (`<team_url>/mcp`) out of the box using your existing authenticated session — no duplicate per-server API keys needed:

```bash
perturn mcp proxy status   # Inspect proxy state and connected tools
perturn mcp proxy on       # Enable Perturn MCP Proxy
perturn mcp proxy off      # Disable Perturn MCP Proxy
perturn mcp tools perturn  # List tools exposed through the proxy
```

---

## Plugin Ecosystem (`perturn-plugins`)

Plugins can bundle slash commands, specialized subagents, `SKILL.md` skills, Markdown rules, lifecycle hooks, MCP servers, TUI themes, and custom stdio JSON-RPC tools.

### Built-in Official Plugin Packs

Bundled directly inside the `perturn` binary (install offline with zero network calls):

| Pack | Install Command | What It Includes |
| --- | --- | --- |
| **Git Workflow** | `perturn plugin install official:git-workflow` | `/commit`, `/pr`, `/review` slash commands, read-only `pr-reviewer` subagent, and git hygiene rules. |
| **Code Quality** | `perturn plugin install official:code-quality` | `/lint`, `/format` slash commands and engineering quality rules. |
| **Security Guard** | `perturn plugin install official:security-guard` | Security rules + cross-platform `before_tool_call` hook blocking `.env` edits (`edit`, `write`, `apply_patch`), `rm -rf /`, and `git push --force`. |
| **Perturn Team** | `perturn plugin install official:perturn-team` | `/board`, `/handoff`, `/standup` slash commands and team collaboration skills. |
| **Rust Dev** | `perturn plugin install official:rust-dev` | `/cargo-check`, `/clippy-fix`, `/test-crate` slash commands, read-only `rust-auditor` subagent, and Rust workspace rules. |
| **Test Engineer** | `perturn plugin install official:test-engineer` | `/gen-tests`, `/tdd`, `/flaky-hunt` slash commands, read-only `coverage-auditor` subagent, and deterministic testing rules. |

### Installing External & Claude Code-Compatible Plugins

`perturn` supports both native `plugin.toml` plugins and **Claude Code plugins** (`.claude-plugin/plugin.json` with `commands/*.md`, `agents/*.md`, `skills/*/SKILL.md`, `rules/*.md`, and `hooks/hooks.json`):

```bash
# From GitHub (HTTPS only; optional @tag, @branch, or @commit)
perturn plugin install github:owner/my-plugin@v1.0.0

# From an HTTPS Git URL
perturn plugin install https://github.com/owner/my-plugin.git

# From a local directory
perturn plugin install ./my-local-plugin
```

Manage installed plugins from the CLI or inside the TUI with **`/plugins`**:

```bash
perturn plugin list                         # Show installed plugins, scope, and SHA-256 pin state
perturn plugin enable my-plugin
perturn plugin disable my-plugin
perturn plugin approve my-plugin            # Re-pin after reviewing local/upstream changes
perturn plugin secret my-plugin API_KEY val # Store scoped plugin secret in OS keychain
perturn plugin remove my-plugin             # Remove user plugin & scrub its secrets
```

### Authoring Custom Plugins

Scaffold a working plugin in `~/.perturn/plugins/<name>` using one of four templates:

```bash
perturn plugin create my-workflow --template declarative  # Commands, rules, skills, subagents
perturn plugin create my-guard    --template hook         # Lifecycle command hooks (before/after tool & turn)
perturn plugin create my-mcp      --template mcp          # Bundled MCP server configuration
perturn plugin create my-rpc      --template rpc          # Stdio JSON-RPC custom tool plugin
```

#### `plugin.toml` Manifest Structure

```toml
[plugin]
id = "acme/release-helper"
name = "Release Helper"
version = "0.1.0"
description = "Release workflow commands and safety checks"
license = "MIT"
min_perturn_version = "0.2.0"

[capabilities]
# Optional list of secret keys injected from OS keychain via `perturn plugin secret`
secrets = ["RELEASE_WEBHOOK_URL"]

[[commands]]
name = "changelog"
description = "Draft release notes since the last git tag"
prompt = """
Inspect git log since the latest tag and draft concise release notes.
Focus area: $ARGUMENTS
"""

[[agents]]
name = "release-auditor"
description = "Read-only release readiness checker"
read_only = true
system_prompt = "Audit version numbers, tests, and breaking changes without modifying files."

[[hooks]]
# Supported lifecycle events (9):
#   before_turn | before_tool_call | after_tool_result | after_turn
#   session_start | pre_compact | post_compact | on_stop | subagent_stop
event = "before_tool_call"
command = "python3"
args = ["hooks/check_tool.py"]
timeout_ms = 15000
```

Claude Code `hooks/hooks.json` event names (`SessionStart`, `PreToolUse`, `PostToolUse`, `PreCompact`, `Stop`, `SubagentStop`) are mapped automatically onto the corresponding Perturn lifecycle hooks.

#### Plugin Security Guarantees

- **SHA-256 Content Pinning:** Every installed plugin directory is hashed into `~/.perturn/plugin-pins.json`. Unexpected file edits put the plugin in a drifted state until you inspect and run `perturn plugin approve <id>`.
- **Workspace Trust Gate:** Project-local plugins inside `<workspace>/.perturn/plugins/` never run until the workspace is trusted via `perturn trust`.
- **Reserved Tool Protection:** Plugin tools are automatically namespaced as `<plugin_slug>__<tool>` and are rejected if they attempt to shadow built-in tools (`read`, `write`, `edit`, `apply_patch`, `grep`, `glob`, `bash`, `todo`, `ask_user`, `attach_image`, `load_skill`, `task`, `tasks`, `batch`, `more_tools`).
- **Scrubbed Hook Environments:** Hook commands run with a scrubbed environment containing only safe system variables plus secrets explicitly scoped to that plugin via `perturn plugin secret`.
