# Configuration, Skills, Rules & Security

This guide covers `~/.perturn/config.toml`, granular tool permissions, open `SKILL.md` / `AGENTS.md` discovery, the customizable local secret redactor, and Perturn CLI's security model.

---

## Configuration Files & Precedence

`perturn` merges configuration from three layers (lowest → highest precedence):

1. **Built-in defaults**
2. **Global config:** `~/.perturn/config.toml` (override root directory with `PERTURN_HOME`)
3. **Project overlay:** `<workspace>/.perturn/config.toml` (security-clamped — see below)
4. **Environment variables & CLI flags** (`--provider`, `--model`, `--effort`, `--sandbox`, `--turn-mode`, `--yes`, `--no-redact`, etc.)

Initialize or inspect your config at any time:

```bash
perturn config init
perturn config path
perturn config show
```

### Full `~/.perturn/config.toml` Example

```toml
default_provider = "openrouter"           # perturn | openrouter | anthropic | openai | openai-chat | gemini | ollama | custom
default_model = "anthropic/claude-sonnet-4"
fast_model = "anthropic/claude-haiku-4"   # Optional: lightweight model used for /compact and summaries
default_effort = "medium"                 # Optional: off | low | medium | high | max
sandbox_mode = "workspace-write"          # Optional: off | read-only | workspace-write | workspace-offline
# Global-only custom TUI footer command (receives JSON context on stdin, prints 1 line)
# statusline_command = "jq -r '\"\\(.model) | \\(.git_branch // \"-\") | \\(.context_pct)%\"'"
approval_policy = "auto-read"             # auto-read | ask-all | full-auto
max_steps_per_turn = 64

[permissions]
# Pattern rules: "<tool>" or "<tool>(<glob-arg-pattern>)"
# Precedence: deny > ask > allow
allow = [
  "bash(cargo test*)",
  "bash(cargo check*)",
  "bash(git status*)",
  "bash(git diff*)",
]
ask = [
  "bash(git push*)",
  "write(*.toml)",
]
deny = [
  "read(.env*)",
  "read(**/*secret*)",
  "bash(rm -rf /*)",
]

[dlp]
# Lightweight client-side secret redaction on tool outputs before LLM egress
enabled = true
# When connected to a Perturn Team server, defer to Perturn Edge DLP by default
disable_on_perturn = true
# Global-only allowlist (literal substrings or glob patterns to skip)
allowlist = [
  "postgres://dev:dev@localhost*",
]

[[dlp.custom_patterns]]
name = "internal_api_token"
pattern = "acme_live_*"

# Add any custom OpenAI-compatible, Anthropic, Responses, or Gemini endpoint:
[providers.local-vllm]
wire = "openai-chat"
base_url = "http://127.0.0.1:8000/v1"
api_key_env = "VLLM_API_KEY"
default_model = "Qwen/Qwen2.5-Coder-32B-Instruct"
```

### Project Config Security Clamps

A repository's `<workspace>/.perturn/config.toml` can customize defaults and **tighten** safeguards, but can never silently weaken your security posture:

- Cannot escalate `approval_policy` (monotonic tightening only — cannot move toward `full-auto`).
- Cannot inject `permissions.allow` rules (only `permissions.ask` and `permissions.deny` are honored from project configs).
- Cannot disable or weaken `sandbox_mode` (monotonic hardening only: `off` < `read-only` / `workspace-write` < `workspace-offline`).
- Cannot set or override `statusline_command` (global `~/.perturn/config.toml` only — prevents untrusted repos from executing shell commands on TUI startup).
- Cannot override `[providers]` definitions or `default_provider`, and clamps `max_steps_per_turn` within safe bounds.
- Cannot disable `[dlp]` (`enabled = false`), cannot weaken `disable_on_perturn`, and cannot add `[dlp] allowlist` bypass entries.

---

## OS Command Sandboxing (`--sandbox`, `/sandbox`)

`perturn` provides explicit OS-level containment for shell (`bash`) commands, controllable via `sandbox_mode` in `config.toml`, `--sandbox` / `PERTURN_SANDBOX`, or live in the TUI with `/sandbox`:

| Mode | Filesystem Access | Network Access | Typical Use |
| --- | --- | --- | --- |
| `off` | Standard workspace permissions | Allowed | Default interactive development |
| `read-only` | Read-only view of workspace & system libs | Blocked (where supported) | Safe exploration & read-only audits |
| `workspace-write` | Read-only OS + writable workspace & temp dir | Allowed | Autonomous builds/tests needing registry access |
| `workspace-offline` | Read-only OS + writable workspace & temp dir | Blocked (unshared network namespace / Seatbelt deny) | Hardened offline CI & `-y` test runs |

**Platform backends:**
- **Linux:** Bubblewrap (`bwrap`) with unshared namespaces, read-only system mounts, writable workspace bind, and `--unshare-net` in `workspace-offline` / `read-only`.
- **macOS:** Seatbelt (`sandbox-exec`) with dynamic profile rules restricting writes to the workspace and blocking outbound network in offline/read-only modes.
- **Windows:** Native **Win32 Job Objects** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` ensuring timeouts/cancels terminate the entire descendant process tree, `JOB_OBJECT_LIMIT_ACTIVE_PROCESS` cap of 16/64 processes, `JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`, and full `JOBOBJECT_BASIC_UI_RESTRICTIONS` blocking clipboard reads/writes, desktop/display tampering, cross-window UI handle access, and shutdown calls) combined with `Restricted` PowerShell execution policy, pinned workspace cwd, and comprehensive ambient secret environment scrubbing (`*_API_KEY`, `*_TOKEN`, `AWS_*`, `GITHUB_TOKEN`, etc.). (Kernel filesystem/network isolation on Windows still requires WSL or AppContainer.)
- **Fail-closed auto-approve guard:** Combining `-y` / `--yes` with a non-`off` sandbox mode refuses to fall back to unsandboxed execution if the native OS sandbox binary is missing.

---

## Custom Statusline (`statusline_command`)

Power users can render a custom single-line footer in the TUI by setting `statusline_command` in **global** `~/.perturn/config.toml` (ignored in project configs for security).

After turn settlement, mode/model/sandbox changes, or session switches, `perturn` runs the command (1-second timeout, scrubbed environment) with a JSON object on `stdin`:

```json
{
  "session_id": "...",
  "provider": "perturn",
  "model": "auto",
  "resolved_model": "anthropic/claude-sonnet-4",
  "turn_mode": "agent",
  "reasoning_effort": "medium",
  "sandbox_mode": "workspace-write",
  "git_branch": "main",
  "context_used": 14200,
  "context_window": 200000,
  "context_pct": 7,
  "cost_usd": 0.0142
}
```

The first line of `stdout` is sanitized (ANSI escape codes and control characters stripped) and displayed in the TUI footer.

---

## Rules (`AGENTS.md`, `CLAUDE.md`) & Open Skills (`SKILL.md`)

`perturn` automatically discovers project instructions, path-scoped rules, monorepo subdirectory rules, and portable `SKILL.md` skills with zero configuration.

### 1. Always-On & Path-Scoped Rules

Loaded automatically on session startup:
- Workspace root `AGENTS.md` and `CLAUDE.md`
- Global `~/.perturn/rules/*.md`
- Workspace `.perturn/rules/*.md` and `.claude/rules/*.md`

To scope a rule file to specific files or directories (lazy activation — injected into context only when the session reads or edits a matching path), add YAML frontmatter with `paths:`:

```markdown
---
paths:
  - "crates/perturn-auth/**"
  - "**/*.sql"
---
Always parameterize SQL queries and avoid logging credentials or tokens.
```

### 2. Monorepo Subdirectory Rules (Lazy)

When the agent reads, writes, edits, or patches a file inside a nested package directory (e.g. `packages/billing/src/invoice.rs`), `perturn` walks up from that file toward the workspace root and lazily loads any nested `AGENTS.md` or `CLAUDE.md` files once per session — keeping monorepo prompts small until a subdirectory is actually touched.

### 3. Open `SKILL.md` Discovery & Invocation

`perturn` scans standard cross-agent skill directories in precedence order (lowest → highest; workspace skills override user skills of the same name):

1. `~/.claude/skills/*/SKILL.md`
2. `~/.agents/skills/*/SKILL.md`
3. `~/.perturn/skills/*/SKILL.md`
4. `<workspace>/.claude/skills/*/SKILL.md`
5. `<workspace>/.agents/skills/*/SKILL.md`
6. `<workspace>/.perturn/skills/*/SKILL.md`

Each skill directory contains a `SKILL.md` with YAML frontmatter:

```markdown
---
name: release-checklist
description: Verify changelog, version bumps, and tests before cutting a release.
---
# Release Checklist

1. Run `cargo fmt --all -- --check` and `cargo test --workspace`.
2. Confirm version numbers match the target tag...
```

**How skills are used:**
- Only lightweight metadata (`name` + `description`) is advertised in the system prompt so dozens of installed skills cost minimal tokens.
- The model can load a skill's full instructions on demand via the **`load_skill`** tool (up to 64 KB).
- You can invoke any discovered skill directly in the TUI by typing **`/<skill-name> [optional instructions]`**.

---

## Customizable Client-Side Secret Redactor (`[dlp]`)

Before tool outputs are sent to an external LLM provider, `perturn` scans them locally using a lightweight, zero-regex-dependency secret redactor and replaces matched secrets with `[REDACTED:<rule>]` (displaying a non-intrusive notice in the TUI).

### Built-in Scanners

| Rule Name | What It Matches |
| --- | --- |
| `pem_private_key` | PEM private key blocks (`-----BEGIN ... PRIVATE KEY-----` through `-----END ... PRIVATE KEY-----`, including truncated blocks) |
| `aws_access_key` | AWS Access Key IDs (`AKIA` + 16 uppercase alphanumeric chars) |
| `github_token` | Classic (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`) and fine-grained (`github_pat_`) GitHub tokens |
| `stripe_live_key` | Stripe live secret keys (`sk_live_...`) |
| `slack_token` | Slack tokens (`xoxb-`, `xoxa-`, `xoxp-`, `xoxr-`, `xoxs-`) |
| `db_url_password` | Embedded passwords in database/broker URLs (`postgres://`, `postgresql://`, `mysql://`, `mongodb://`, `mongodb+srv://`, `redis://`, `rediss://`, `amqp://`, `amqps://`) |

### Custom Patterns, Allowlist & Perturn Behavior

- **Custom rules:** Add `[[dlp.custom_patterns]]` entries with a `name` and literal substring or glob `pattern` (e.g., `pattern = "internal_tok_*"`) in global or project `config.toml`.
- **Allowlist (global config only):** Skip known test fixtures or local dev URLs using `[dlp] allowlist = [...]`.
- **Perturn Team deferral:** By default (`disable_on_perturn = true`), local redaction defers to Perturn's Edge DLP when connected to a Perturn server so policies aren't duplicated. Set `disable_on_perturn = false` if you also want client-side redaction on Perturn-routed traffic.
- **One-off override:** Pass `--no-redact` on the CLI to bypass local redaction for a single run.

---

## Security & Privacy Architecture

- **Safe Rust with Audited FFI Boundaries:** `unsafe_code = "deny"` workspace-wide across all 10 crates, with two small audited `#[cfg(windows)]` Win32 FFI modules (DPAPI credential protection and Win32 Job Objects process sandboxing).
- **OS Credential Stores:** Perturn access keys, refresh tokens, MCP OAuth/bearer tokens, and plugin secrets are stored in Windows DPAPI (with volatile plaintext zero-wipe), macOS Keychain, or Linux Secret Service — never left in plaintext JSON.
- **Private Filesystem Permissions:** `~/.perturn/`, `sessions.db`, `remote.json`, and lockfiles are written atomically with `0700` directory / `0600` file permissions.
- **Workspace Trust Pins (`perturn trust`):** Project-local executable configs (`.perturn/mcp.json`, `.perturn/hooks.toml`, `.perturn/plugins/`) will not execute until you explicitly run `perturn trust`. Trust pins are bound to the SHA-256 hash of those files (including symlink detection and target hashing) — any git pull, symlink retargeting, or modification invalidates the pin until re-approved.
- **Subprocess Hygiene:** Stdio MCP servers, plugin hooks, and git plugin installers execute with scrubbed environments (preventing ambient API keys from leaking into third-party scripts) and reject `..` path traversal and non-HTTPS URLs.
- **Fail-Closed Policy Gate:** When connected to a Perturn Team server, `GET /me/harness` policy constraints are enforced inside `perturn-llm` before any network request is made.
