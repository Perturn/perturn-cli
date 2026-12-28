//! Versioned wire protocol, canonical message types, turn modes, structured approvals,
//! JSON-RPC v2 Extension Host frames, and lifecycle events for `perturn-cli`.

pub mod rpc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Wire protocol version negotiated on `initialize`.
pub const PROTOCOL_VERSION: &str = "2.0";

/// Supported native LLM wire protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireProtocol {
    /// OpenAI Chat Completions (`/v1/chat/completions`) — Perturn Router, OpenRouter, Ollama, vLLM, OpenAI.
    #[serde(alias = "openai-chat")]
    OpenAiChat,
    /// Anthropic Messages API (`/v1/messages`) — explicit prompt caching & extended thinking.
    AnthropicMessages,
    /// OpenAI Responses API (`/v1/responses`) — reasoning item persistence & structured item stream.
    #[serde(alias = "openai-responses")]
    OpenAiResponses,
    /// Google Gemini native streaming API (`streamGenerateContent`) — `thoughtSignature` preservation.
    GeminiNative,
}

impl WireProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiResponses => "openai-responses",
            Self::GeminiNative => "gemini-native",
        }
    }
}

/// First-class reasoning / extended thinking effort level carried across providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningEffort {
    Off,
    Low,
    Medium,
    High,
    Max,
}

/// Error returned when parsing a [`ReasoningEffort`] from a string fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid reasoning effort '{0}' (expected one of: off, low, medium, high, max)")]
pub struct ParseReasoningEffortError(pub String);

impl ReasoningEffort {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Max,
            Self::Max => Self::Off,
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReasoningEffort {
    type Err = ParseReasoningEffortError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "max" => Ok(Self::Max),
            _ => Err(ParseReasoningEffortError(s.to_string())),
        }
    }
}

/// First-class turn mode carried directly in turn requests (no string-prefix hacks).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TurnMode {
    /// Full coding agent: reads, writes, edits, shell commands, subagents, MCP.
    #[default]
    Agent,
    /// Read-only exploration: reads, searches, and explains without mutating anything.
    Ask,
    /// Read-only planning: explores codebase and proposes a structured plan before editing.
    Plan,
    /// Scoped edits: may only edit/write the explicitly listed workspace files, no shell.
    Edit { allowed_files: Vec<String> },
}

/// Canonical message role across all LLM providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Canonical content block supporting multimodal inputs, signed thinking, and tool calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        /// Provider-specific signature or encrypted reasoning token for multi-turn round-tripping
        /// (Anthropic `signature`, Gemini `thoughtSignature`, OpenAI Responses encrypted item).
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    Image {
        media_type: String,
        data_base64: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Vec<ToolResultContent>,
        #[serde(default)]
        is_error: bool,
    },
}

/// Content returned inside a tool result (text or image).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContent {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data_base64: String,
    },
}

/// Canonical conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<DateTime<Utc>>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
            timestamp: Some(Utc::now()),
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
            timestamp: Some(Utc::now()),
        }
    }
}

/// Token usage and estimated/actual cost for a turn or LLM step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// Structured file diff emitted with edit/write tool results and approval requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub unified_diff: String,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub truncated: bool,
}

/// Inline image attachment emitted by a tool call (e.g. `attach_image`) for visual TUI/client display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImageAttachment {
    pub label: String,
    pub media_type: String,
    pub data_base64: String,
}

/// Risk level attached to tool approval prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRisk {
    Low,
    Medium,
    High,
}

/// Structured UI request sent from the core to the TUI or an attached RPC client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiRequest {
    Approval {
        request_id: String,
        tool_name: String,
        title: String,
        summary: String,
        risk: ApprovalRisk,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        diff: Option<FileDiff>,
    },
    Select {
        request_id: String,
        title: String,
        options: Vec<String>,
    },
    Input {
        request_id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
    },
    Notify {
        level: NotifyLevel,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyLevel {
    Info,
    Warning,
    Error,
}

/// Client response to an interactive `UiRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiResponse {
    Approval {
        request_id: String,
        decision: ApprovalDecision,
        #[serde(skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    Select {
        request_id: String,
        selected_index: Option<usize>,
    },
    Input {
        request_id: String,
        value: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

/// High-level attention state for desktop trays, notifications, and mobile clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionState {
    Idle,
    Working,
    NeedsYou { title: String },
}

/// Prompt section size & token breakdown emitted for context budget inspection and auto-compaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudget {
    pub system_bytes: usize,
    pub rules_bytes: usize,
    pub tools_bytes: usize,
    pub history_bytes: usize,
    pub tool_outputs_bytes: usize,
    pub estimated_tokens: u64,
    pub window_tokens: u64,
    pub utilization_pct: u8,
}

/// Lifecycle state for an in-process Tokio subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Starting,
    Running,
    Done,
    Error,
    Aborted,
}

/// Lifecycle events emitted by the core during a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        turn_id: String,
        mode: TurnMode,
    },
    MessageDelta {
        turn_id: String,
        text: String,
    },
    ThinkingDelta {
        turn_id: String,
        text: String,
    },
    ToolStarted {
        turn_id: String,
        tool_use_id: String,
        name: String,
        summary: String,
    },
    ToolProgress {
        turn_id: String,
        tool_use_id: String,
        chunk: String,
    },
    ToolFinished {
        turn_id: String,
        tool_use_id: String,
        name: String,
        is_error: bool,
        duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        diff: Option<FileDiff>,
        #[serde(skip_serializing_if = "Option::is_none")]
        overflow_path: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImageAttachment>,
    },
    UiRequest {
        request: UiRequest,
    },
    AttentionChanged {
        state: AttentionState,
    },
    ContextUsage {
        used_tokens: u64,
        window_tokens: u64,
    },
    ModelResolved {
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    CompactionFinished {
        messages_before: usize,
        messages_after: usize,
        bytes_saved: usize,
        summary: String,
    },
    SubagentProgress {
        subagent_id: String,
        label: String,
        status: SubagentStatus,
        detail: String,
    },
    TurnSettled {
        turn_id: String,
        usage: TokenUsage,
        aborted: bool,
    },
    Error {
        message: String,
        retryable: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_mode_roundtrip() {
        let modes = [
            TurnMode::Agent,
            TurnMode::Ask,
            TurnMode::Edit {
                allowed_files: vec!["src/main.rs".to_string()],
            },
        ];
        for mode in modes {
            let json = serde_json::to_string(&mode).expect("serialize turn mode");
            let parsed: TurnMode = serde_json::from_str(&json).expect("deserialize turn mode");
            assert_eq!(parsed, mode);
        }
    }

    #[test]
    fn thinking_signature_roundtrip() {
        let block = ContentBlock::Thinking {
            text: "checking types".to_string(),
            signature: Some("sig_abc123".to_string()),
        };
        let json = serde_json::to_string(&block).expect("serialize thinking");
        let parsed: ContentBlock = serde_json::from_str(&json).expect("deserialize thinking");
        assert_eq!(parsed, block);
    }

    #[test]
    fn approval_event_roundtrip() {
        let event = AgentEvent::UiRequest {
            request: UiRequest::Approval {
                request_id: "req_1".to_string(),
                tool_name: "edit".to_string(),
                title: "Edit src/lib.rs".to_string(),
                summary: "Replace 2 lines".to_string(),
                risk: ApprovalRisk::Medium,
                command: None,
                diff: Some(FileDiff {
                    path: "src/lib.rs".to_string(),
                    unified_diff: "-old\n+new\n".to_string(),
                    added_lines: 1,
                    removed_lines: 1,
                    truncated: false,
                }),
            },
        };
        let json = serde_json::to_string(&event).expect("serialize event");
        let parsed: AgentEvent = serde_json::from_str(&json).expect("deserialize event");
        assert_eq!(parsed, event);
    }

    #[test]
    fn reasoning_effort_parsing_display_serde_and_cycling() {
        let cases = [
            ("off", ReasoningEffort::Off),
            ("OFF", ReasoningEffort::Off),
            ("none", ReasoningEffort::Off),
            ("None", ReasoningEffort::Off),
            ("low", ReasoningEffort::Low),
            ("Low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("med", ReasoningEffort::Medium),
            ("MED", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
            ("HIGH", ReasoningEffort::High),
            ("max", ReasoningEffort::Max),
            (" Max ", ReasoningEffort::Max),
        ];
        for (input, expected) in cases {
            let parsed: ReasoningEffort = input.parse().expect("parse valid effort");
            assert_eq!(parsed, expected);
        }

        assert!("ultra".parse::<ReasoningEffort>().is_err());
        assert!("".parse::<ReasoningEffort>().is_err());

        let ordered = [
            (ReasoningEffort::Off, "off"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Max, "max"),
        ];
        for (effort, expected_str) in ordered {
            assert_eq!(effort.as_str(), expected_str);
            assert_eq!(effort.to_string(), expected_str);
            let json = serde_json::to_string(&effort).expect("serialize effort");
            assert_eq!(json, format!("\"{expected_str}\""));
            let roundtrip: ReasoningEffort =
                serde_json::from_str(&json).expect("deserialize effort");
            assert_eq!(roundtrip, effort);
        }

        assert_eq!(ReasoningEffort::Off.next(), ReasoningEffort::Low);
        assert_eq!(ReasoningEffort::Low.next(), ReasoningEffort::Medium);
        assert_eq!(ReasoningEffort::Medium.next(), ReasoningEffort::High);
        assert_eq!(ReasoningEffort::High.next(), ReasoningEffort::Max);
        assert_eq!(ReasoningEffort::Max.next(), ReasoningEffort::Off);
    }
}
