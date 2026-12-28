//! Extensible lifecycle hook pipeline (`session_start`, `before_turn`, `before_tool_call`,
//! `after_tool_result`, `after_turn`, `pre_compact`, `post_compact`, `on_stop`, `subagent_stop`)
//! used by both native Rust plugins and the JSON-RPC v2 Extension Host bridge.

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

/// Decision returned by a `pre_compact` hook.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreCompactOutcome {
    pub block_reason: Option<String>,
    pub custom_instructions: Option<String>,
}

/// Async plugin hook trait implemented by native extensions and the RPC Extension Host bridge.
#[async_trait]
pub trait AgentHook: Send + Sync {
    async fn on_session_start(&self, _session_id: &str, _workspace: &str) -> Option<String> {
        None
    }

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

    async fn pre_compact(
        &self,
        _session_id: &str,
        _message_count: usize,
        _used_tokens: usize,
    ) -> PreCompactOutcome {
        PreCompactOutcome::default()
    }

    async fn post_compact(
        &self,
        _session_id: &str,
        _messages_before: usize,
        _messages_after: usize,
        _summary: &str,
    ) {
    }

    async fn on_stop(&self, _session_id: &str, _reason: &str) {}

    async fn on_subagent_stop(
        &self,
        _subagent_id: &str,
        _label: &str,
        _succeeded: bool,
        _summary: &str,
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

    pub async fn run_session_start(&self, session_id: &str, workspace: &str) -> Option<String> {
        let mut combined: Option<String> = None;
        for hook in self.snapshot() {
            if let Some(note) = hook.on_session_start(session_id, workspace).await
                && !note.trim().is_empty()
            {
                match &mut combined {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&note);
                    }
                    None => combined = Some(note),
                }
            }
        }
        combined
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

    pub async fn run_pre_compact(
        &self,
        session_id: &str,
        message_count: usize,
        used_tokens: usize,
    ) -> PreCompactOutcome {
        let mut combined = PreCompactOutcome::default();
        for hook in self.snapshot() {
            let res = hook
                .pre_compact(session_id, message_count, used_tokens)
                .await;
            if let Some(instructions) = res.custom_instructions
                && !instructions.trim().is_empty()
            {
                match &mut combined.custom_instructions {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&instructions);
                    }
                    None => combined.custom_instructions = Some(instructions),
                }
            }
            if res.block_reason.is_some() {
                combined.block_reason = res.block_reason;
                break;
            }
        }
        combined
    }

    pub async fn run_post_compact(
        &self,
        session_id: &str,
        messages_before: usize,
        messages_after: usize,
        summary: &str,
    ) {
        for hook in self.snapshot() {
            hook.post_compact(session_id, messages_before, messages_after, summary)
                .await;
        }
    }

    pub async fn run_on_stop(&self, session_id: &str, reason: &str) {
        for hook in self.snapshot() {
            hook.on_stop(session_id, reason).await;
        }
    }

    pub async fn run_subagent_stop(
        &self,
        subagent_id: &str,
        label: &str,
        succeeded: bool,
        summary: &str,
    ) {
        for hook in self.snapshot() {
            hook.on_subagent_stop(subagent_id, label, succeeded, summary)
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct NoopHook;

    #[async_trait]
    impl AgentHook for NoopHook {}

    struct RecordingHook {
        session_note: Option<String>,
        pre_compact_outcome: PreCompactOutcome,
        events: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl AgentHook for RecordingHook {
        async fn on_session_start(&self, session_id: &str, workspace: &str) -> Option<String> {
            if let Ok(mut guard) = self.events.lock() {
                guard.push(format!("session_start:{session_id}:{workspace}"));
            }
            self.session_note.clone()
        }

        async fn pre_compact(
            &self,
            session_id: &str,
            message_count: usize,
            used_tokens: usize,
        ) -> PreCompactOutcome {
            if let Ok(mut guard) = self.events.lock() {
                guard.push(format!(
                    "pre_compact:{session_id}:{message_count}:{used_tokens}"
                ));
            }
            self.pre_compact_outcome.clone()
        }

        async fn post_compact(
            &self,
            session_id: &str,
            messages_before: usize,
            messages_after: usize,
            summary: &str,
        ) {
            if let Ok(mut guard) = self.events.lock() {
                guard.push(format!(
                    "post_compact:{session_id}:{messages_before}->{messages_after}:{summary}"
                ));
            }
        }

        async fn on_stop(&self, session_id: &str, reason: &str) {
            if let Ok(mut guard) = self.events.lock() {
                guard.push(format!("on_stop:{session_id}:{reason}"));
            }
        }

        async fn on_subagent_stop(
            &self,
            subagent_id: &str,
            label: &str,
            succeeded: bool,
            summary: &str,
        ) {
            if let Ok(mut guard) = self.events.lock() {
                guard.push(format!(
                    "subagent_stop:{subagent_id}:{label}:{succeeded}:{summary}"
                ));
            }
        }
    }

    #[tokio::test]
    async fn default_hook_methods_are_noops() {
        let registry = HookRegistry::new();
        registry.register(Arc::new(NoopHook));

        assert_eq!(registry.run_session_start("s1", "/repo").await, None);
        assert_eq!(
            registry.run_pre_compact("s1", 10, 4000).await,
            PreCompactOutcome::default()
        );
        registry.run_post_compact("s1", 10, 2, "condensed").await;
        registry.run_on_stop("s1", "completed").await;
        registry
            .run_subagent_stop("sub-1", "reviewer", true, "all good")
            .await;
    }

    #[tokio::test]
    async fn registry_aggregates_session_start_and_short_circuits_pre_compact() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let registry = HookRegistry::new();

        registry.register(Arc::new(RecordingHook {
            session_note: Some("note-1".to_string()),
            pre_compact_outcome: PreCompactOutcome {
                block_reason: None,
                custom_instructions: Some("keep error traces".to_string()),
            },
            events: Arc::clone(&events),
        }));
        registry.register(Arc::new(RecordingHook {
            session_note: Some("   ".to_string()),
            pre_compact_outcome: PreCompactOutcome {
                block_reason: Some("hold compaction".to_string()),
                custom_instructions: Some("keep file list".to_string()),
            },
            events: Arc::clone(&events),
        }));
        registry.register(Arc::new(RecordingHook {
            session_note: Some("note-2".to_string()),
            pre_compact_outcome: PreCompactOutcome {
                block_reason: None,
                custom_instructions: Some("should-not-run".to_string()),
            },
            events: Arc::clone(&events),
        }));

        let note = registry.run_session_start("sess-1", "/work").await;
        assert_eq!(note.as_deref(), Some("note-1\nnote-2"));

        let compact = registry.run_pre_compact("sess-1", 42, 90_000).await;
        assert_eq!(compact.block_reason.as_deref(), Some("hold compaction"));
        assert_eq!(
            compact.custom_instructions.as_deref(),
            Some("keep error traces\nkeep file list")
        );

        registry
            .run_post_compact("sess-1", 42, 4, "summary text")
            .await;
        registry.run_on_stop("sess-1", "user_exit").await;
        registry
            .run_subagent_stop("sub-7", "auditor", false, "timed out")
            .await;

        let log = events.lock().expect("lock").clone();
        assert!(log.contains(&"session_start:sess-1:/work".to_string()));
        assert!(log.contains(&"pre_compact:sess-1:42:90000".to_string()));
        assert!(log.contains(&"post_compact:sess-1:42->4:summary text".to_string()));
        assert!(log.contains(&"on_stop:sess-1:user_exit".to_string()));
        assert!(log.contains(&"subagent_stop:sub-7:auditor:false:timed out".to_string()));
        // Third hook was skipped after second hook blocked pre_compact.
        assert_eq!(
            log.iter().filter(|e| e.starts_with("pre_compact:")).count(),
            2
        );
    }
}
