//! Bidirectional JSON-RPC 2.0 wire frames and Extension Host types (`PROTOCOL_VERSION = "2.0"`).
//!
//! Both the client/host and `perturn --mode rpc` share one newline-delimited JSON stream:
//! - Client → Core requests (`initialize`, `turn.start`, `session.*`, `host.register_*`, `ui.respond`, ...)
//! - Core → Client notifications (`turn.started`, `message.delta`, `tool.*`, `ui.request`, `turn.settled`, ...)
//! - Core → Host reverse requests (`host.invoke_tool`, `host.invoke_hook`)

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    AgentEvent, AttentionState, ContentBlock, ContextBudget, FileDiff, SubagentStatus,
    ToolResultContent, TurnMode, UiResponse,
};

pub const JSONRPC_VERSION: &str = "2.0";

/// Standard JSON-RPC 2.0 error codes plus Perturn-specific codes.
pub mod error_codes {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
    pub const TURN_BUSY: i32 = -32001;
    pub const SESSION_NOT_FOUND: i32 = -32002;
    pub const HOST_CALL_FAILED: i32 = -32010;
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

/// Outbound or inbound JSON-RPC 2.0 request or notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    pub fn request(id: impl Into<Value>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id.into()),
            method: method.into(),
            params,
        }
    }

    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: None,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 response matched by `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// Decoded inbound JSON-RPC 2.0 message (either a Request/Notification or a Response to a reverse call).
#[derive(Debug, Clone, PartialEq)]
pub enum InboundFrame {
    Request(RpcRequest),
    Response(RpcResponse),
}

impl InboundFrame {
    /// Parses one JSONL line as either a request/notification (has `method`) or a response.
    pub fn parse_line(line: &str) -> Result<Self, RpcError> {
        let cleaned = line.trim_start_matches('\u{feff}').trim();
        let val: Value = serde_json::from_str(cleaned)
            .map_err(|e| RpcError::new(error_codes::PARSE_ERROR, format!("invalid JSON: {e}")))?;
        if val.get("method").is_some() {
            let req: RpcRequest = serde_json::from_value(val).map_err(|e| {
                RpcError::new(
                    error_codes::INVALID_REQUEST,
                    format!("malformed request: {e}"),
                )
            })?;
            Ok(Self::Request(req))
        } else if val.get("id").is_some()
            && (val.get("result").is_some() || val.get("error").is_some())
        {
            let resp: RpcResponse = serde_json::from_value(val).map_err(|e| {
                RpcError::new(
                    error_codes::INVALID_REQUEST,
                    format!("malformed response: {e}"),
                )
            })?;
            Ok(Self::Response(resp))
        } else {
            Err(RpcError::new(
                error_codes::INVALID_REQUEST,
                "frame must contain either `method` or `id`+(`result`|`error`)",
            ))
        }
    }
}

/// Parameters for `initialize`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InitializeParams {
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub protocol_version: Option<String>,
}

/// Result returned by `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitializeResult {
    pub protocol_version: String,
    pub server_name: String,
    pub server_version: String,
    pub session_id: Uuid,
    pub provider: String,
    pub model: String,
    pub workspace: String,
    pub capabilities: ServerCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct ServerCapabilities {
    pub extension_host: bool,
    pub turn_modes: bool,
    pub structured_approvals: bool,
    pub paginated_messages: bool,
    pub in_process_subagents: bool,
}

/// Parameters for `turn.start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnStartParams {
    pub text: String,
    #[serde(default)]
    pub images: Vec<ContentBlock>,
    #[serde(default)]
    pub mode: TurnMode,
    #[serde(default)]
    pub model_override: Option<String>,
}

/// Parameters for `turn.steer` and `turn.follow_up`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnQueueParams {
    pub text: String,
    #[serde(default)]
    pub mode: Option<TurnMode>,
}

/// Parameters for `session.messages` (cursor-paginated).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMessagesParams {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Parameters for `session.list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionListParams {
    #[serde(default)]
    pub workspace_only: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Parameters for `session.switch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSwitchParams {
    pub session_id: Uuid,
}

/// Parameters for `model.set`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSetParams {
    pub model: String,
}

/// Parameters for `session.fork`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionForkParams {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub up_to_seq: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
}

/// Snapshot returned by `session.state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStateResult {
    pub session_id: Uuid,
    pub provider: String,
    pub model: String,
    pub workspace: String,
    pub is_working: bool,
    pub message_count: usize,
    pub attention: AttentionState,
    pub context_budget: ContextBudget,
}

/// Parameters for `ui.respond`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiRespondParams {
    pub response: UiResponse,
}

/// Tool specification registered dynamically by an external Extension Host (`host.register_tools`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterToolsParams {
    pub tools: Vec<HostToolSpec>,
}

/// Slash command metadata registered by an Extension Host (`host.register_commands`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCommandSpec {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterCommandsParams {
    pub commands: Vec<HostCommandSpec>,
}

/// Lifecycle hook points supported by the Extension Host protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    SessionStart,
    BeforeTurn,
    BeforeToolCall,
    AfterToolResult,
    AfterTurn,
    PreCompact,
    PostCompact,
    OnStop,
    SubagentStop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterHooksParams {
    pub hooks: Vec<HookPoint>,
}

/// Parameters sent by Core → Host on `host.invoke_tool`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInvokeToolParams {
    pub name: String,
    pub input: Value,
    pub turn_mode: TurnMode,
}

/// Result returned by Host → Core for `host.invoke_tool`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInvokeToolResult {
    pub content: Vec<ToolResultContent>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub diff: Option<FileDiff>,
    #[serde(default)]
    pub overflow_path: Option<String>,
}

/// Parameters sent by Core → Host on `host.invoke_hook`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInvokeHookParams {
    pub hook: HookPoint,
    pub payload: Value,
}

/// Decision returned by Host → Core for `host.invoke_hook`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostHookDecision {
    /// `"continue"`, `"block"`, or `"modify"`.
    #[serde(default = "default_continue")]
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub modified_input: Option<Value>,
    #[serde(default)]
    pub system_note: Option<String>,
    #[serde(default)]
    pub custom_instructions: Option<String>,
}

fn default_continue() -> String {
    "continue".to_string()
}

/// Converts a core [`AgentEvent`] into its versioned JSON-RPC 2.0 notification (`method` + `params`).
pub fn agent_event_to_notification(event: &AgentEvent) -> RpcRequest {
    let method = match event {
        AgentEvent::TurnStarted { .. } => "turn.started",
        AgentEvent::MessageDelta { .. } => "message.delta",
        AgentEvent::ThinkingDelta { .. } => "thinking.delta",
        AgentEvent::ToolStarted { .. } => "tool.started",
        AgentEvent::ToolProgress { .. } => "tool.progress",
        AgentEvent::ToolFinished { .. } => "tool.finished",
        AgentEvent::UiRequest { .. } => "ui.request",
        AgentEvent::AttentionChanged { .. } => "attention.changed",
        AgentEvent::ContextUsage { .. } => "context.usage",
        AgentEvent::ModelResolved { .. } => "model.resolved",
        AgentEvent::CompactionFinished { .. } => "compaction.finished",
        AgentEvent::SubagentProgress { .. } => "subagent.progress",
        AgentEvent::TurnSettled { .. } => "turn.settled",
        AgentEvent::Error { .. } => "error",
    };
    let params = serde_json::to_value(event).unwrap_or(Value::Null);
    RpcRequest::notification(method, params)
}

/// Reference helper ensuring `SubagentStatus` is imported cleanly for schema consumers.
pub const fn subagent_status_is_terminal(status: SubagentStatus) -> bool {
    matches!(
        status,
        SubagentStatus::Done | SubagentStatus::Error | SubagentStatus::Aborted
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TokenUsage;
    use serde_json::json;

    #[test]
    fn parses_inbound_requests_notifications_and_responses() {
        let req_line = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"client_name":"perturn-harness"}}"#;
        let parsed = InboundFrame::parse_line(req_line).expect("parse req");
        assert!(matches!(parsed, InboundFrame::Request(r) if r.method == "initialize"));

        let resp_line = r#"{"jsonrpc":"2.0","id":7,"result":{"action":"continue"}}"#;
        let parsed_resp = InboundFrame::parse_line(resp_line).expect("parse resp");
        assert!(matches!(parsed_resp, InboundFrame::Response(r) if r.id == json!(7)));

        // Leading UTF-8 BOM + whitespace must be stripped cleanly.
        let bom_line = format!("\u{feff}  {req_line}  ");
        let parsed_bom = InboundFrame::parse_line(&bom_line).expect("parse bom req");
        assert!(matches!(parsed_bom, InboundFrame::Request(r) if r.method == "initialize"));

        let decision: HostHookDecision = serde_json::from_value(json!({
            "action": "continue",
            "custom_instructions": "Keep build errors"
        }))
        .expect("deserialize HostHookDecision");
        assert_eq!(
            decision.custom_instructions.as_deref(),
            Some("Keep build errors")
        );
    }

    #[test]
    fn maps_agent_events_to_versioned_rpc_notifications() {
        let ev = AgentEvent::TurnSettled {
            turn_id: "t1".to_string(),
            usage: TokenUsage::default(),
            aborted: false,
        };
        let note = agent_event_to_notification(&ev);
        assert_eq!(note.jsonrpc, "2.0");
        assert!(note.id.is_none());
        assert_eq!(note.method, "turn.settled");
        assert_eq!(note.params["turn_id"], "t1");
    }

    #[test]
    fn serializes_all_hook_points_as_snake_case() {
        let cases = [
            (HookPoint::SessionStart, "session_start"),
            (HookPoint::BeforeTurn, "before_turn"),
            (HookPoint::BeforeToolCall, "before_tool_call"),
            (HookPoint::AfterToolResult, "after_tool_result"),
            (HookPoint::AfterTurn, "after_turn"),
            (HookPoint::PreCompact, "pre_compact"),
            (HookPoint::PostCompact, "post_compact"),
            (HookPoint::OnStop, "on_stop"),
            (HookPoint::SubagentStop, "subagent_stop"),
        ];
        for (variant, expected) in cases {
            let encoded = serde_json::to_value(variant).expect("serialize HookPoint");
            assert_eq!(encoded, json!(expected));
            let decoded: HookPoint =
                serde_json::from_value(encoded).expect("deserialize HookPoint");
            assert_eq!(decoded, variant);
        }
    }
}
