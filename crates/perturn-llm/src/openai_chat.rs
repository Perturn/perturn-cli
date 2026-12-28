//! OpenAI Chat Completions (`/v1/chat/completions`) streaming wire adapter.
//!
//! Covers Perturn Router, OpenRouter, Ollama, vLLM, LM Studio, DeepSeek, Kimi, Groq, and OpenAI.

use std::collections::BTreeMap;

use perturn_protocol::{
    ContentBlock, Message, ReasoningEffort, Role, TokenUsage, ToolResultContent,
};
use serde_json::{Value, json};

use crate::sse::SseEvent;
use crate::{LlmError, LlmRequest, StreamEvent};

/// Builds the `/v1/chat/completions` JSON request body.
pub fn build_request_body(req: &LlmRequest) -> Value {
    let mut messages = Vec::new();
    if !req.system_prompt.trim().is_empty() {
        messages.push(json!({
            "role": "system",
            "content": req.system_prompt,
        }));
    }

    for msg in &req.messages {
        encode_message(msg, &mut messages);
    }

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });

    if let Some(max) = req.max_tokens {
        body["max_tokens"] = json!(max);
    }

    if let Some(effort) = match req.reasoning_effort {
        None | Some(ReasoningEffort::Off) => None,
        Some(ReasoningEffort::Low) => Some("low"),
        Some(ReasoningEffort::Medium) => Some("medium"),
        Some(ReasoningEffort::High | ReasoningEffort::Max) => Some("high"),
    } {
        body["reasoning_effort"] = Value::String(effort.to_string());
    }

    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    body
}

fn encode_message(msg: &Message, out: &mut Vec<Value>) {
    match msg.role {
        Role::System => {
            let text = collect_text(&msg.content);
            if !text.is_empty() {
                out.push(json!({ "role": "system", "content": text }));
            }
        }
        Role::User => {
            let mut tool_results = Vec::new();
            let mut parts = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    ContentBlock::Image {
                        media_type,
                        data_base64,
                    } => {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!("data:{media_type};base64,{data_base64}")
                            }
                        }));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        tool_results.push(json!({
                            "role": "tool",
                            "tool_call_id": tool_use_id,
                            "content": flatten_tool_result(content),
                        }));
                    }
                    ContentBlock::Thinking { .. } | ContentBlock::ToolUse { .. } => {}
                }
            }
            out.extend(tool_results);
            if parts.len() == 1
                && let Some(text) = parts[0].get("text").and_then(Value::as_str)
            {
                out.push(json!({ "role": "user", "content": text }));
            } else if !parts.is_empty() {
                out.push(json!({ "role": "user", "content": parts }));
            }
        }
        Role::Assistant => {
            let text = collect_text(&msg.content);
            let tool_calls: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => Some(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string()),
                        }
                    })),
                    _ => None,
                })
                .collect();

            let mut obj = json!({ "role": "assistant" });
            if !text.is_empty() {
                obj["content"] = Value::String(text);
            } else if !tool_calls.is_empty() {
                obj["content"] = Value::Null;
            }
            if !tool_calls.is_empty() {
                obj["tool_calls"] = Value::Array(tool_calls);
            }
            out.push(obj);
        }
        Role::Tool => {
            for block in &msg.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } = block
                {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_use_id,
                        "content": flatten_tool_result(content),
                    }));
                }
            }
        }
    }
}

fn collect_text(blocks: &[ContentBlock]) -> String {
    let mut s = String::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            s.push_str(text);
        }
    }
    s
}

fn flatten_tool_result(content: &[ToolResultContent]) -> String {
    let mut parts = Vec::new();
    for item in content {
        match item {
            ToolResultContent::Text { text } => parts.push(text.clone()),
            ToolResultContent::Image { media_type, .. } => {
                parts.push(format!("[image attachment: {media_type}]"));
            }
        }
    }
    parts.join("\n")
}

/// Stateful decoder for OpenAI Chat Completions SSE events.
#[derive(Debug, Default)]
pub struct OpenAiChatStreamDecoder {
    open_calls: BTreeMap<usize, String>,
    stop_reason: Option<String>,
    resolved_model: Option<String>,
    done_emitted: bool,
}

impl OpenAiChatStreamDecoder {
    #[allow(clippy::too_many_lines)]
    pub fn decode(&mut self, sse: &SseEvent) -> Result<Vec<StreamEvent>, LlmError> {
        let data = sse.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            return Ok(self.finish());
        }

        let val: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Protocol(format!("invalid openai-chat SSE JSON: {e}")))?;
        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error");
            return Err(LlmError::Protocol(msg.to_string()));
        }

        let mut out = Vec::new();

        if self.resolved_model.is_none()
            && let Some(model) = val.get("model").and_then(Value::as_str)
            && !model.is_empty()
        {
            self.resolved_model = Some(model.to_string());
            out.push(StreamEvent::ResponseMeta {
                model: Some(model.to_string()),
                tier: None,
                cost_usd: None,
            });
        }

        if let Some(choices) = val.get("choices").and_then(Value::as_array)
            && let Some(choice) = choices.first()
        {
            if let Some(delta) = choice.get("delta") {
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(thinking) = delta.get(key).and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        out.push(StreamEvent::ThinkingDelta(thinking.to_string()));
                        break;
                    }
                }
                if let Some(text) = delta.get("content").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(StreamEvent::TextDelta(text.to_string()));
                }
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc in tool_calls {
                        let idx =
                            usize::try_from(tc.get("index").and_then(Value::as_u64).unwrap_or(0))
                                .unwrap_or(0);
                        let func = tc.get("function");
                        if let std::collections::btree_map::Entry::Vacant(entry) =
                            self.open_calls.entry(idx)
                        {
                            let id = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map_or_else(|| format!("call_{idx}"), ToString::to_string);
                            let name = func
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            entry.insert(id.clone());
                            out.push(StreamEvent::ToolCallStart { id, name });
                        }
                        if let Some(args) = func
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            && !args.is_empty()
                            && let Some(id) = self.open_calls.get(&idx)
                        {
                            out.push(StreamEvent::ToolCallArgsDelta {
                                id: id.clone(),
                                delta: args.to_string(),
                            });
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
                && !reason.is_empty()
            {
                self.stop_reason = Some(reason.to_string());
                self.close_open_calls(&mut out);
            }
        }

        if let Some(usage) = val.get("usage").and_then(Value::as_object) {
            let input_tokens = usage
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output_tokens = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read_tokens = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cost_usd = usage.get("cost").and_then(Value::as_f64);
            out.push(StreamEvent::Usage(TokenUsage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens: 0,
                cost_usd,
            }));
        }

        Ok(out)
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        let mut out = Vec::new();
        self.close_open_calls(&mut out);
        out.push(StreamEvent::Done {
            stop_reason: self
                .stop_reason
                .take()
                .unwrap_or_else(|| "stop".to_string()),
        });
        out
    }

    fn close_open_calls(&mut self, out: &mut Vec<StreamEvent>) {
        let calls = std::mem::take(&mut self.open_calls);
        for (_, id) in calls {
            out.push(StreamEvent::ToolCallEnd { id });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::WireProtocol;

    fn sample_request(reasoning_effort: Option<ReasoningEffort>) -> LlmRequest {
        LlmRequest {
            provider: "openai".to_string(),
            wire: WireProtocol::OpenAiChat,
            model: "o3".to_string(),
            system_prompt: "sys".to_string(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: None,
            reasoning_effort,
            extra_headers: BTreeMap::new(),
        }
    }

    #[test]
    fn reasoning_effort_maps_to_chat_completions_field() {
        for effort in [None, Some(ReasoningEffort::Off)] {
            let body = build_request_body(&sample_request(effort));
            assert!(body.get("reasoning_effort").is_none());
        }

        let cases = [
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Max, "high"),
        ];
        for (effort, expected) in cases {
            let body = build_request_body(&sample_request(Some(effort)));
            assert_eq!(body["reasoning_effort"], expected);
        }
    }
}
