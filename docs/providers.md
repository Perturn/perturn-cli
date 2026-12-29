# Providers, Routing & Authentication

`perturn-cli` ships with **4 native streaming wire adapters** and zero external SDK dependencies.

## Supported Wire Protocols

| Wire Adapter | Endpoint | Providers | Highlights |
| --- | --- | --- | --- |
| `openai-chat` | `/v1/chat/completions` | Perturn Router, OpenRouter, OpenAI Chat, Ollama, vLLM, DeepSeek, Groq | Streaming reasoning + tool calls, router decision telemetry (`x-router-model` + `/router/decisions`), `/v1/models` catalog |
| `anthropic-messages` | `/v1/messages` | Anthropic | Explicit `cache_control` prompt caching, extended thinking + `signature` round-tripping, multimodal tool results |
| `openai-responses` | `/v1/responses` | OpenAI | Reasoning item persistence, structured item SSE stream |
| `gemini-native` | `/v1beta/models/...:streamGenerateContent` | Google Gemini | Native `thoughtSignature` preservation, multimodal tool results, `/v1beta/models` catalog |

## Built-in Providers

| Provider | Default Wire | Auth Source | Default Model |
| --- | --- | --- | --- |
| `perturn` | `openai-chat` | `perturn login` (`remote.json` + OS credential store) | `auto` (smart router) |
| `openrouter` | `openai-chat` | `OPENROUTER_API_KEY` | `anthropic/claude-sonnet-4` |
| `anthropic` | `anthropic-messages` | `ANTHROPIC_API_KEY` | `claude-sonnet-4-20250514` |
| `openai` | `openai-responses` | `OPENAI_API_KEY` | `gpt-5` |
| `openai-chat` | `openai-chat` | `OPENAI_API_KEY` | `gpt-4.1` |
| `gemini` | `gemini-native` | `GEMINI_API_KEY` | `gemini-2.5-pro` |
| `ollama` | `openai-chat` | None (`http://127.0.0.1:11434/v1`) | `qwen2.5-coder:32b` |

## Perturn Team / Router Login

Authenticate once using the browser device-authorization flow (with OS-native secret storage — Windows DPAPI, macOS Keychain, or Linux Secret Service):

```bash
perturn login
# or for self-hosted team servers:
perturn login --url https://team.example.com
# or headless setup-token exchange:
perturn connect --url https://app.perturn.ai --setup-token <token>
```

Verify your active connection, credential store, and provider keys at any time:

```bash
perturn doctor
```

When connected to a Perturn Team server:
- `perturn` defaults to `perturn/auto` (smart routing) unless `--provider` / `--model` is explicitly passed.
- Each request includes `X-Omp-*` and `X-Agentdox-*` workspace/session/subagent headers.
- The TUI footer and `/cost` display the exact model & tier selected by the router (e.g. `perturn/auto → anthropic/claude-sonnet-4 [mid]`).
- `/model` populates live suggestions from `/v1/models` and supports both inline autocomplete (`/model son`) and a searchable picker modal (bare `/model`).

## Reasoning Effort Mapping (`--effort`, `/effort`, `Shift+Tab`)

`perturn` supports five portable reasoning effort tiers (`off`, `low`, `medium`, `high`, `max`) and translates them natively for each wire protocol:

| Wire Adapter | How `ReasoningEffort` Is Sent |
| --- | --- |
| `anthropic-messages` | Extended `thinking` budget (`budget_tokens` scaled per level; omitted when `off`) |
| `openai-responses` | `reasoning: { effort: "low" \| "medium" \| "high" }` (omitted when `off`) |
| `openai-chat` | `reasoning_effort` field (`low` / `medium` / `high` when enabled) |
| `gemini-native` | `generationConfig.thinkingConfig.thinkingBudget` scaled per level (`0` when `off`) |

Configure a persistent default with `default_effort = "medium"` in `~/.perturn/config.toml`, override per run with `--effort high` (or `PERTURN_EFFORT=high`), or cycle live in the TUI with `Shift+Tab` / `/effort`.

## Configuration File (`~/.perturn/config.toml`)

Create a starter config with `perturn config init`:

```toml
default_provider = "openrouter"
default_model = "anthropic/claude-sonnet-4"
fast_model = "anthropic/claude-haiku-4" # optional: used for /compact and summaries
default_effort = "medium"               # optional: off | low | medium | high | max
approval_policy = "auto-read"           # auto-read | ask-all | full-auto
max_steps_per_turn = 64

[providers.custom-vllm]
wire = "openai-chat"
base_url = "http://localhost:8000/v1"
api_key_env = "VLLM_API_KEY"
default_model = "qwen2.5-coder-32b"
```

Project-level overrides can be placed in `<workspace>/.perturn/config.toml` (with security clamps preventing silent escalation). See [Configuration, Skills, Rules & Security](configuration-and-security.md) for `[permissions]` rules and `[dlp]` secret redaction settings.
