//! Extensible lifecycle hook pipeline (`before_turn`, `before_tool_call`, `after_tool_result`,
//! `after_turn`) used by both native Rust plugins and the JSON-RPC v2 Extension Host bridge.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use perturn_protocol::{TokenUsage, TurnMode};
use perturn_tools::ToolOutput;
use serde_json::Value;

/// Decision returned by a `before_turn` hook.
#[derive(Debug, Clone, Default)]
pub struct BeforeTurnOutcome {
    pub block_reason: Option<String>,
    pub system_note: Option<String>,
}

/// Decision returned by a `before_tool_call` hook.
#[derive(Debug, Clone, Default)]
pub struct BeforeToolOutcome {
    pub block_reason: Option<String>,
    pub modified_input: Option<Value>,
}

/// Async plugin hook trait implemented by native extensions and the RPC Extension Host bridge.
#[async_trait]
pub trait AgentHook: Send + Sync {
    async fn before_turn(
        &self,
        _turn_id: &str,
        _user_text: &str,
        _mode: &TurnMode,
    ) -> BeforeTurnOutcome {
        BeforeTurnOutcome::default()
    }

    async fn before_tool_call(
        &self,
        _turn_id: &str,
        _tool_name: &str,
        _input: &Value,
        _mode: &TurnMode,
    ) -> BeforeToolOutcome {
        BeforeToolOutcome::default()
    }

    async fn after_tool_result(&self, _turn_id: &str, _tool_name: &str, _output: &mut ToolOutput) {}

    async fn after_turn(
        &self,
        _turn_id: &str,
        _final_text: &str,
        _usage: &TokenUsage,
        _aborted: bool,
    ) {
    }
}

/// Thread-safe list of hooks attached to an [`crate::AgentSession`].
#[derive(Default, Clone)]
pub struct HookRegistry {
    hooks: Arc<RwLock<Vec<Arc<dyn AgentHook>>>>,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, hook: Arc<dyn AgentHook>) {
        if let Ok(mut guard) = self.hooks.write() {
            guard.push(hook);
        }
    }

    fn snapshot(&self) -> Vec<Arc<dyn AgentHook>> {
        self.hooks.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub async fn run_before_turn(
        &self,
        turn_id: &str,
        user_text: &str,
        mode: &TurnMode,
    ) -> BeforeTurnOutcome {
        let mut combined = BeforeTurnOutcome::default();
        for hook in self.snapshot() {
            let res = hook.before_turn(turn_id, user_text, mode).await;
            if let Some(note) = res.system_note
                && !note.trim().is_empty()
            {
                match &mut combined.system_note {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&note);
                    }
                    None => combined.system_note = Some(note),
                }
            }
            if res.block_reason.is_some() {
                combined.block_reason = res.block_reason;
                break;
            }
        }
        combined
    }

    pub async fn run_before_tool_call(
        &self,
        turn_id: &str,
        tool_name: &str,
        mut input: Value,
        mode: &TurnMode,
    ) -> Result<Value, String> {
        for hook in self.snapshot() {
            let res = hook
                .before_tool_call(turn_id, tool_name, &input, mode)
                .await;
            if let Some(reason) = res.block_reason {
                return Err(reason);
            }
            if let Some(modified) = res.modified_input {
                input = modified;
            }
        }
        Ok(input)
    }

    pub async fn run_after_tool_result(
        &self,
        turn_id: &str,
        tool_name: &str,
        output: &mut ToolOutput,
    ) {
        for hook in self.snapshot() {
            hook.after_tool_result(turn_id, tool_name, output).await;
        }
    }

    pub async fn run_after_turn(
        &self,
        turn_id: &str,
        final_text: &str,
        usage: &TokenUsage,
        aborted: bool,
    ) {
        for hook in self.snapshot() {
            hook.after_turn(turn_id, final_text, usage, aborted).await;
        }
    }
}
