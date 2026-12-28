//! Canonical LLM streaming interface, provider policy enforcement, and all four native
//! streaming wire adapters:
//! - OpenAI Chat Completions (`/v1/chat/completions`)
//! - Anthropic Messages (`/v1/messages`)
//! - OpenAI Responses (`/v1/responses`)
//! - Google Gemini Native (`streamGenerateContent`)

pub mod anthropic;
pub mod client;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;
pub mod sse;

use std::collections::BTreeMap;

use async_trait::async_trait;
use perturn_protocol::{Message, TokenUsage, WireProtocol};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;

pub use client::{AuthScheme, HttpLlmClient, ProviderEndpoint};
pub use perturn_protocol::ReasoningEffort;

/// Fail-closed provider allowlist policy (mirrors Perturn's `GET /me/harness` policy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderPolicy {
    /// Standalone open-source mode: any configured provider is permitted.
    AllowAll,
    /// Enterprise / team mode: only explicitly named providers (e.g. `["perturn"]`) may run.
    AllowList(Vec<String>),
}

impl ProviderPolicy {
    pub fn is_allowed(&self, provider: &str) -> bool {
        match self {
            Self::AllowAll => true,
            Self::AllowList(allowed) => allowed
                .iter()
                .any(|item| item.eq_ignore_ascii_case(provider)),
        }
    }
}

/// JSON Schema declaration of a tool passed to the LLM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDeclaration {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Canonical streaming request sent to any wire adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmRequest {
    pub provider: String,
    pub wire: WireProtocol,
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDeclaration>,
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    pub extra_headers: BTreeMap<String, String>,
}

/// Incremental events emitted by a wire adapter while streaming one assistant step.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ThinkingSignature(String),
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        id: String,
        delta: String,
    },
    ToolCallEnd {
        id: String,
    },
    ResponseMeta {
        model: Option<String>,
        tier: Option<String>,
        cost_usd: Option<f64>,
    },
    Usage(TokenUsage),
    Done {
        stop_reason: String,
    },
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("provider '{provider}' is blocked by active provider policy")]
    ProviderDisallowed { provider: String },
    #[error("missing API key for provider '{provider}' (expected env var {env_var})")]
    MissingApiKey { provider: String, env_var: String },
    #[error("upstream HTTP {status}: {message}")]
    HttpStatus {
        status: u16,
        message: String,
        retryable: bool,
    },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("malformed SSE/JSON payload from provider: {0}")]
    Protocol(String),
}

/// Provider-agnostic async streaming interface consumed by `perturn-core`.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn stream(
        &self,
        req: &LlmRequest,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError>;

    /// Best-effort discovery of available model IDs from the provider (`GET /v1/models`).
    async fn list_models(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_policy_enforces_allowlist_case_insensitively() {
        let policy = ProviderPolicy::AllowList(vec!["perturn".to_string()]);
        assert!(policy.is_allowed("perturn"));
        assert!(policy.is_allowed("Perturn"));
        assert!(!policy.is_allowed("openai"));
    }
}
