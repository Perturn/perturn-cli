# Perturn Wire Protocol v2 (`perturn --mode rpc`)

`perturn --mode rpc` speaks **bidirectional JSON-RPC 2.0** over newline-delimited JSON (`stdin` / `stdout`, UTF-8, one JSON object per line). Logs and diagnostics go strictly to `stderr`.

This protocol replaces legacy `pi --mode rpc` hosts with:
- First-class typed **`TurnMode`** (`agent`, `ask`, `edit`) instead of string-prefix hacks
- Structured **`UiRequest::Approval`** payloads carrying exact unified `FileDiff` hunks and risk levels
- Cursor-paginated **`session.messages`** (preventing multi-megabyte single-line JSON dumps)
- Explicit **`turn.settled`** events separate from low-level LLM step completion
- Bidirectional **Extension Host** methods (`host.register_tools`, `host.register_hooks`, `host.invoke_tool`, `host.invoke_hook`) so external TypeScript/host tools and lifecycle hooks run cleanly without monkey-patching the agent core

---

## Framing

Every line on `stdin` and `stdout` is a standard JSON-RPC 2.0 object:

- **Request:** `{"jsonrpc":"2.0","id":1,"method":"...","params":{...}}`
- **Notification:** `{"jsonrpc":"2.0","method":"...","params":{...}}` (no `id`)
- **Response:** `{"jsonrpc":"2.0","id":1,"result":{...}}` or `{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"..."}}`

Both the Host and Core may send requests over the same full-duplex stream. In-flight Core → Host calls (`host.invoke_tool`, `host.invoke_hook`) and interactive `ui.request` → `ui.respond` flows are correlated asynchronously while turns stream, so the protocol never deadlocks.

---

## Client / Host → Core Methods

### Session & Turn Control

| Method | Params | Result |
|---|---|---|
| `initialize` | `{ client_name?, client_version?, protocol_version? }` | `{ protocol_version: "2.0", server_name, server_version, session_id, provider, model, workspace, capabilities }` |
| `turn.start` | `{ text, images?: ContentBlock[], mode?: TurnMode, model_override?: string }` | `{ accepted: true }` (streams notifications asynchronously until `turn.settled`) |
| `turn.steer` | `{ text }` | `{ queued: true }` (injected between tool steps without aborting) |
| `turn.follow_up` | `{ text, mode? }` | `{ queued: boolean, started?: boolean }` (runs automatically after active turn settles) |
| `turn.abort` | `{}` | `{ aborted: true }` |
| `session.state` | `{}` | `{ session_id, provider, model, workspace, is_working, message_count, attention, context_budget }` |
| `session.messages` | `{ session_id?, after_seq?, limit? }` | `{ session_id, entries: SessionEntry[], has_more: boolean, next_after_seq?: number }` |
| `session.list` | `{ workspace_only?: boolean, limit?: number }` | `{ sessions: SessionSummary[] }` |
| `session.new` | `{}` | `{ session_id }` |
| `session.switch` | `{ session_id }` | `{ session_id }` |
| `session.fork` | `{ session_id?, up_to_seq?, title? }` | `SessionSummary` |
| `session.compact` | `{}` | `{ compacted: boolean, messages_before?, messages_after? }` |
| `commands.list` | `{}` | `{ commands: [{ name, description }] }` |
| `ui.respond` | `{ response: UiResponse }` | `{ matched: boolean }` |
| `shutdown` | `{}` | `{ ok: true }` (cancels active turn and exits cleanly) |

### Extension Host Registration

| Method | Params | Result |
|---|---|---|
| `host.register_tools` | `{ tools: [{ name, description, input_schema, read_only? }] }` | `{ registered: string[] }` |
| `host.register_commands` | `{ commands: [{ name, description }] }` | `{ registered: number }` |
| `host.register_hooks` | `{ hooks: ("before_turn" \| "before_tool_call" \| "after_tool_result" \| "after_turn")[] }` | `{ registered: number }` |

---

## Core → Client / Host Notifications

Notifications carry `"type"` + event fields inside `params`:

- `turn.started` — `{ type: "turn_started", turn_id, mode }`
- `message.delta` — `{ type: "message_delta", turn_id, text }`
- `thinking.delta` — `{ type: "thinking_delta", turn_id, text }`
- `tool.started` — `{ type: "tool_started", turn_id, tool_use_id, name, summary }`
- `tool.progress` — `{ type: "tool_progress", turn_id, tool_use_id, chunk }`
- `tool.finished` — `{ type: "tool_finished", turn_id, tool_use_id, name, is_error, duration_ms, diff?, overflow_path? }`
- `ui.request` — `{ type: "ui_request", request: Approval \| Select \| Input \| Notify }`
- `attention.changed` — `{ type: "attention_changed", state: Idle \| Working \| NeedsYou }`
- `context.usage` — `{ type: "context_usage", used_tokens, window_tokens }`
- `compaction.finished` — `{ type: "compaction_finished", messages_before, messages_after, bytes_saved, summary }`
- `subagent.progress` — `{ type: "subagent_progress", subagent_id, label, status, detail }`
- `turn.settled` — `{ type: "turn_settled", turn_id, usage, aborted }`
- `error` — `{ type: "error", message, retryable }`

---

## Core → Extension Host Reverse Requests

### `host.invoke_tool`
Sent when the LLM calls a tool registered via `host.register_tools`:
```json
{"jsonrpc":"2.0","id":1,"method":"host.invoke_tool","params":{"name":"team_lookup","input":{"key":"release"},"turn_mode":{"mode":"agent"}}}
```
Host responds:
```json
{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"v2.0-ready"}],"is_error":false}}
```

### `host.invoke_hook`
Sent at each subscribed lifecycle hook point (`before_turn`, `before_tool_call`, `after_tool_result`, `after_turn`):
```json
{"jsonrpc":"2.0","id":2,"method":"host.invoke_hook","params":{"hook":"before_turn","payload":{"turn_id":"...","user_text":"...","mode":{"mode":"agent"}}}}
```
Host responds with a `HostHookDecision`:
```json
{"jsonrpc":"2.0","id":2,"result":{"action":"continue","system_note":"Optional hidden context note"}}
```
Supported `action` values:
- `"continue"` — proceed normally (optionally appending `system_note` on `before_turn`)
- `"block"` — block the turn or tool call with `reason`
- `"modify"` — replace tool call arguments with `modified_input` on `before_tool_call`

---

## Error Codes

| Code | Meaning |
|---|---|
| `-32700` | Parse error (invalid JSON) |
| `-32600` | Invalid JSON-RPC frame |
| `-32601` | Method not found |
| `-32602` | Invalid params |
| `-32603` | Internal error |
| `-32001` | Turn busy (`turn.start` while a turn is already running) |
| `-32002` | Session not found |
| `-32010` | Extension Host reverse call failed or timed out |
