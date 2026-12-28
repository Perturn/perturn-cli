//! Anthropic Messages API (`/v1/messages`) streaming wire adapter.
//!
//! Features:
//! - Explicit `cache_control: { type: "ephemeral" }` breakpoints on system prompt & tools.
//! - Native extended `thinking` + cryptographic `signature` round-tripping across tool turns.
//! - Multimodal `tool_result` blocks (text + images).

use std::collections::BTreeMap;

use perturn_protocol::{ContentBlock, Message, Role, TokenUsage, ToolResultContent};
use serde_json::{Value, json};

use crate::sse::SseEvent;
use crate::{LlmError, LlmRequest, StreamEvent};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8_192;

/// Builds the `/v1/messages` JSON request body with prompt caching breakpoints.
pub fn build_request_body(req: &LlmRequest) -> Value {
    let mut messages = Vec::new();
    for msg in &req.messages {
        if let Some(encoded) = encode_message(msg) {
            messages.push(encoded);
        }
    }

    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "messages": messages,
        "stream": true,
    });

    if !req.system_prompt.trim().is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": req.system_prompt,
            "cache_control": { "type": "ephemeral" }
        }]);
    }

    if !req.tools.is_empty() {
        let last_idx = req.tools.len() - 1;
        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                });
                if i == last_idx {
                    tool["cache_control"] = json!({ "type": "ephemeral" });
                }
                tool
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    body
}

fn encode_message(msg: &Message) -> Option<Value> {
    let role = match msg.role {
        Role::System => return None,
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
    };

    let mut blocks = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            ContentBlock::Thinking {
                text,
                signature: Some(sig),
            } => {
                blocks.push(json!({
                    "type": "thinking",
                    "thinking": text,
                    "signature": sig,
                }));
            }
            ContentBlock::Image {
                media_type,
                data_base64,
            } => {
                blocks.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": data_base64,
                    }
                }));
            }
            ContentBlock::ToolUse { id, name, input } => {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": input,
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let items: Vec<Value> = content
                    .iter()
                    .map(|c| match c {
                        ToolResultContent::Text { text } => {
                            json!({ "type": "text", "text": text })
                        }
                        ToolResultContent::Image {
                            media_type,
                            data_base64,
                        } => json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": media_type,
                                "data": data_base64,
                            }
                        }),
                    })
                    .collect();
                blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": items,
                    "is_error": is_error,
                }));
            }
            _ => {}
        }
    }

    if blocks.is_empty() {
        return None;
    }
    Some(json!({ "role": role, "content": blocks }))
}

/// Stateful decoder for Anthropic Messages SSE events.
#[derive(Debug, Default)]
pub struct AnthropicStreamDecoder {
    tool_blocks: BTreeMap<usize, String>,
    usage: TokenUsage,
    stop_reason: Option<String>,
    done_emitted: bool,
}

impl AnthropicStreamDecoder {
    #[allow(clippy::too_many_lines)]
    pub fn decode(&mut self, sse: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        let data = sse.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Protocol(format!("invalid anthropic SSE JSON: {e}")))?;

        let event_type = sse
            .event
            .as_deref()
            .or_else(|| val.get("type").and_then(Value::as_str))
            .unwrap_or("");

        let mut out = Vec::new();
        match event_type {
            "message_start" => {
                if let Some(u) = val
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .and_then(Value::as_object)
                {
                    self.usage.input_tokens =
                        u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.usage.cache_read_tokens = u
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.usage.cache_write_tokens = u
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let idx = usize::try_from(val.get("index").and_then(Value::as_u64).unwrap_or(0))
                    .unwrap_or(0);
                if let Some(block) = val.get("content_block")
                    && block.get("type").and_then(Value::as_str) == Some("tool_use")
                {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.tool_blocks.insert(idx, id.clone());
                    out.push(StreamEvent::ToolCallStart { id, name });
                }
            }
            "content_block_delta" => {
                let idx = usize::try_from(val.get("index").and_then(Value::as_u64).unwrap_or(0))
                    .unwrap_or(0);
                if let Some(delta) = val.get("delta") {
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                out.push(StreamEvent::TextDelta(t.to_string()));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                out.push(StreamEvent::ThinkingDelta(t.to_string()));
                            }
                        }
                        "signature_delta" => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str)
                                && !sig.is_empty()
                            {
                                out.push(StreamEvent::ThinkingSignature(sig.to_string()));
                            }
                        }
                        "input_json_delta" => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                                && !partial.is_empty()
                                && let Some(id) = self.tool_blocks.get(&idx)
                            {
                                out.push(StreamEvent::ToolCallArgsDelta {
                                    id: id.clone(),
                                    delta: partial.to_string(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let idx = usize::try_from(val.get("index").and_then(Value::as_u64).unwrap_or(0))
                    .unwrap_or(0);
                if let Some(id) = self.tool_blocks.remove(&idx) {
                    out.push(StreamEvent::ToolCallEnd { id });
                }
            }
            "message_delta" => {
                if let Some(reason) = val
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(u) = val.get("usage").and_then(Value::as_object)
                    && let Some(out_tok) = u.get("output_tokens").and_then(Value::as_u64)
                {
                    self.usage.output_tokens = out_tok;
                }
            }
            "message_stop" => {
                out.extend(self.finish());
            }
            "error" => {
                let msg = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("anthropic stream error");
                return Err(LlmError::Protocol(msg.to_string()));
            }
            _ => {}
        }

        Ok(out)
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        let mut out = Vec::new();
        let remaining = std::mem::take(&mut self.tool_blocks);
        for (_, id) in remaining {
            out.push(StreamEvent::ToolCallEnd { id });
        }
        out.push(StreamEvent::Usage(self.usage.clone()));
        out.push(StreamEvent::Done {
            stop_reason: self
                .stop_reason
                .take()
                .unwrap_or_else(|| "end_turn".to_string()),
        });
        out
    }
}
