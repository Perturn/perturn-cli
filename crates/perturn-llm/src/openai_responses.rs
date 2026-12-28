//! OpenAI Responses API (`/v1/responses`) streaming wire adapter.
//!
//! Supports structured item-based streaming, function calls, and reasoning item persistence.

use std::collections::BTreeMap;

use perturn_protocol::{
    ContentBlock, Message, ReasoningEffort, Role, TokenUsage, ToolResultContent,
};
use serde_json::{Value, json};

use crate::sse::SseEvent;
use crate::{LlmError, LlmRequest, StreamEvent};

/// Builds the `/v1/responses` JSON request body.
pub fn build_request_body(req: &LlmRequest) -> Value {
    let mut input_items = Vec::new();
    for msg in &req.messages {
        encode_message(msg, &mut input_items);
    }

    let mut body = json!({
        "model": req.model,
        "input": input_items,
        "stream": true,
    });

    if !req.system_prompt.trim().is_empty() {
        body["instructions"] = Value::String(req.system_prompt.clone());
    }
    if let Some(max) = req.max_tokens {
        body["max_output_tokens"] = json!(max);
    }

    if let Some(effort) = match req.reasoning_effort {
        None | Some(ReasoningEffort::Off) => None,
        Some(ReasoningEffort::Low) => Some("low"),
        Some(ReasoningEffort::Medium) => Some("medium"),
        Some(ReasoningEffort::High | ReasoningEffort::Max) => Some("high"),
    } {
        body["reasoning"] = json!({ "effort": effort });
    }

    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    body
}

fn encode_message(msg: &Message, out: &mut Vec<Value>) {
    match msg.role {
        Role::System => {}
        Role::User | Role::Tool => {
            let mut user_parts = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        user_parts.push(json!({ "type": "input_text", "text": text }));
                    }
                    ContentBlock::Image {
                        media_type,
                        data_base64,
                    } => {
                        user_parts.push(json!({
                            "type": "input_image",
                            "image_url": format!("data:{media_type};base64,{data_base64}"),
                        }));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        let output = content
                            .iter()
                            .map(|c| match c {
                                ToolResultContent::Text { text } => text.clone(),
                                ToolResultContent::Image { media_type, .. } => {
                                    format!("[image: {media_type}]")
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        out.push(json!({
                            "type": "function_call_output",
                            "call_id": tool_use_id,
                            "output": output,
                        }));
                    }
                    _ => {}
                }
            }
            if !user_parts.is_empty() {
                out.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": user_parts,
                }));
            }
        }
        Role::Assistant => {
            let mut text_parts = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Thinking {
                        text,
                        signature: Some(enc),
                    } => {
                        out.push(json!({
                            "type": "reasoning",
                            "summary": [{ "type": "summary_text", "text": text }],
                            "encrypted_content": enc,
                        }));
                    }
                    ContentBlock::Text { text } if !text.is_empty() => {
                        text_parts.push(json!({ "type": "output_text", "text": text }));
                    }
                    ContentBlock::ToolUse { id, name, input } => {
                        out.push(json!({
                            "type": "function_call",
                            "call_id": id,
                            "name": name,
                            "arguments": serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string()),
                        }));
                    }
                    _ => {}
                }
            }
            if !text_parts.is_empty() {
                out.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": text_parts,
                }));
            }
        }
    }
}

/// Stateful decoder for OpenAI Responses SSE events.
#[derive(Debug, Default)]
pub struct OpenAiResponsesStreamDecoder {
    /// Maps Responses `item_id` -> `call_id`.
    item_to_call: BTreeMap<String, String>,
    open_calls: Vec<String>,
    usage: Option<TokenUsage>,
    stop_reason: Option<String>,
    done_emitted: bool,
}

impl OpenAiResponsesStreamDecoder {
    #[allow(clippy::too_many_lines)]
    pub fn decode(&mut self, sse: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        let data = sse.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Protocol(format!("invalid openai-responses SSE JSON: {e}")))?;

        let event_type = sse
            .event
            .as_deref()
            .or_else(|| val.get("type").and_then(Value::as_str))
            .unwrap_or("");

        let mut out = Vec::new();
        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    out.push(StreamEvent::TextDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    out.push(StreamEvent::ThinkingDelta(delta.to_string()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("call_0")
                        .to_string();
                    let item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or(&call_id)
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.item_to_call.insert(item_id, call_id.clone());
                    self.open_calls.push(call_id.clone());
                    out.push(StreamEvent::ToolCallStart { id: call_id, name });
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = val.get("item_id").and_then(Value::as_str).unwrap_or("");
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                    && let Some(call_id) = self.item_to_call.get(item_id)
                {
                    out.push(StreamEvent::ToolCallArgsDelta {
                        id: call_id.clone(),
                        delta: delta.to_string(),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    match item.get("type").and_then(Value::as_str).unwrap_or("") {
                        "function_call" => {
                            let call_id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if let Some(pos) = self.open_calls.iter().position(|c| c == &call_id) {
                                self.open_calls.remove(pos);
                                out.push(StreamEvent::ToolCallEnd { id: call_id });
                            }
                        }
                        "reasoning" => {
                            if let Some(enc) = item.get("encrypted_content").and_then(Value::as_str)
                                && !enc.is_empty()
                            {
                                out.push(StreamEvent::ThinkingSignature(enc.to_string()));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(resp) = val.get("response") {
                    if let Some(status) = resp.get("status").and_then(Value::as_str) {
                        self.stop_reason = Some(status.to_string());
                    }
                    if let Some(u) = resp.get("usage").and_then(Value::as_object) {
                        self.usage = Some(TokenUsage {
                            input_tokens: u
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            output_tokens: u
                                .get("output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            cache_read_tokens: u
                                .get("input_tokens_details")
                                .and_then(|d| d.get("cached_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            cache_write_tokens: 0,
                            cost_usd: None,
                        });
                    }
                }
                out.extend(self.finish());
            }
            "response.failed" | "error" => {
                let msg = val
                    .get("error")
                    .or_else(|| val.get("response").and_then(|r| r.get("error")))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("openai responses stream error");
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
        for id in std::mem::take(&mut self.open_calls) {
            out.push(StreamEvent::ToolCallEnd { id });
        }
        if let Some(usage) = self.usage.take() {
            out.push(StreamEvent::Usage(usage));
        }
        out.push(StreamEvent::Done {
            stop_reason: self
                .stop_reason
                .take()
                .unwrap_or_else(|| "completed".to_string()),
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::WireProtocol;

    fn sample_request(reasoning_effort: Option<ReasoningEffort>) -> LlmRequest {
        LlmRequest {
            provider: "openai".to_string(),
            wire: WireProtocol::OpenAiResponses,
            model: "gpt-5".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: None,
            reasoning_effort,
            extra_headers: BTreeMap::new(),
        }
    }

    #[test]
    fn reasoning_effort_maps_to_responses_reasoning_object() {
        for effort in [None, Some(ReasoningEffort::Off)] {
            let body = build_request_body(&sample_request(effort));
            assert!(body.get("reasoning").is_none());
        }

        let cases = [
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Max, "high"),
        ];
        for (effort, expected) in cases {
            let body = build_request_body(&sample_request(Some(effort)));
            assert_eq!(body["reasoning"], json!({ "effort": expected }));
        }
    }
}
