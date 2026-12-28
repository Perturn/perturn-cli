//! Google Gemini Native (`streamGenerateContent?alt=sse`) wire adapter.
//!
//! Preserves `thought` + `thoughtSignature` across multi-turn tool calls and passes API keys
//! via the `x-goog-api-key` header rather than query parameters.

use std::collections::HashMap;

use perturn_protocol::{ContentBlock, Message, Role, TokenUsage, ToolResultContent};
use serde_json::{Value, json};

use crate::sse::SseEvent;
use crate::{LlmError, LlmRequest, StreamEvent};

/// Builds the Gemini `streamGenerateContent` JSON request body.
pub fn build_request_body(req: &LlmRequest) -> Value {
    // Map tool_use_id -> function name so `functionResponse` can include the exact tool name.
    let mut call_names: HashMap<String, String> = HashMap::new();
    for msg in &req.messages {
        for block in &msg.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                call_names.insert(id.clone(), name.clone());
            }
        }
    }

    let mut contents = Vec::new();
    for msg in &req.messages {
        if let Some(encoded) = encode_message(msg, &call_names) {
            contents.push(encoded);
        }
    }

    let mut body = json!({ "contents": contents });

    if !req.system_prompt.trim().is_empty() {
        body["systemInstruction"] = json!({
            "parts": [{ "text": req.system_prompt }]
        });
    }

    if let Some(max) = req.max_tokens {
        body["generationConfig"] = json!({ "maxOutputTokens": max });
    }

    if !req.tools.is_empty() {
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
    }

    body
}

fn encode_message(msg: &Message, call_names: &HashMap<String, String>) -> Option<Value> {
    let role = match msg.role {
        Role::System => return None,
        Role::User | Role::Tool => "user",
        Role::Assistant => "model",
    };

    let mut parts = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                parts.push(json!({ "text": text }));
            }
            ContentBlock::Thinking { text, signature } => {
                let mut part = json!({ "thought": true, "text": text });
                if let Some(sig) = signature {
                    part["thoughtSignature"] = Value::String(sig.clone());
                }
                parts.push(part);
            }
            ContentBlock::Image {
                media_type,
                data_base64,
            } => {
                parts.push(json!({
                    "inlineData": {
                        "mimeType": media_type,
                        "data": data_base64,
                    }
                }));
            }
            ContentBlock::ToolUse { id, name, input } => {
                parts.push(json!({
                    "functionCall": {
                        "id": id,
                        "name": name,
                        "args": input,
                    }
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let name = call_names
                    .get(tool_use_id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string());
                let text = content
                    .iter()
                    .filter_map(|c| match c {
                        ToolResultContent::Text { text } => Some(text.as_str()),
                        ToolResultContent::Image { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let response_obj = if *is_error {
                    json!({ "error": text })
                } else {
                    json!({ "output": text })
                };
                parts.push(json!({
                    "functionResponse": {
                        "id": tool_use_id,
                        "name": name,
                        "response": response_obj,
                    }
                }));
                for c in content {
                    if let ToolResultContent::Image {
                        media_type,
                        data_base64,
                    } = c
                    {
                        parts.push(json!({
                            "inlineData": {
                                "mimeType": media_type,
                                "data": data_base64,
                            }
                        }));
                    }
                }
            }
            ContentBlock::Text { .. } => {}
        }
    }

    if parts.is_empty() {
        return None;
    }
    Some(json!({ "role": role, "parts": parts }))
}

/// Stateful decoder for Gemini `streamGenerateContent?alt=sse` chunks.
#[derive(Debug, Default)]
pub struct GeminiStreamDecoder {
    next_call_seq: usize,
    usage: Option<TokenUsage>,
    stop_reason: Option<String>,
    done_emitted: bool,
}

impl GeminiStreamDecoder {
    #[allow(clippy::too_many_lines)]
    pub fn decode(&mut self, sse: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        let data = sse.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Protocol(format!("invalid gemini SSE JSON: {e}")))?;
        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("gemini stream error");
            return Err(LlmError::Protocol(msg.to_string()));
        }

        let mut out = Vec::new();
        if let Some(cand) = val
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(parts) = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    let is_thought = part
                        .get("thought")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        if is_thought {
                            out.push(StreamEvent::ThinkingDelta(text.to_string()));
                        } else {
                            out.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    if let Some(sig) = part.get("thoughtSignature").and_then(Value::as_str)
                        && !sig.is_empty()
                    {
                        out.push(StreamEvent::ThinkingSignature(sig.to_string()));
                    }
                    if let Some(fc) = part.get("functionCall") {
                        let id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map_or_else(
                                || {
                                    let n = self.next_call_seq;
                                    self.next_call_seq += 1;
                                    format!("gemini_call_{n}")
                                },
                                ToString::to_string,
                            );
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = fc
                            .get("args")
                            .cloned()
                            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                        let args_str =
                            serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                        out.push(StreamEvent::ToolCallStart {
                            id: id.clone(),
                            name,
                        });
                        out.push(StreamEvent::ToolCallArgsDelta {
                            id: id.clone(),
                            delta: args_str,
                        });
                        out.push(StreamEvent::ToolCallEnd { id });
                    }
                }
            }
            if let Some(reason) = cand.get("finishReason").and_then(Value::as_str)
                && !reason.is_empty()
            {
                self.stop_reason = Some(reason.to_string());
            }
        }

        if let Some(u) = val.get("usageMetadata").and_then(Value::as_object) {
            self.usage = Some(TokenUsage {
                input_tokens: u
                    .get("promptTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: u
                    .get("candidatesTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cache_read_tokens: u
                    .get("cachedContentTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cache_write_tokens: 0,
                cost_usd: None,
            });
        }

        Ok(out)
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        let mut out = Vec::new();
        if let Some(usage) = self.usage.take() {
            out.push(StreamEvent::Usage(usage));
        }
        out.push(StreamEvent::Done {
            stop_reason: self
                .stop_reason
                .take()
                .unwrap_or_else(|| "STOP".to_string()),
        });
        out
    }
}
