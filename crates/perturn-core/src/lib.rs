//! Core Perturn agent engine: streaming turn loop, turn-mode enforcement, approval engine,
//! Perturn router header middleware, rules/skills discovery, context compaction, subagents,
//! and SQLite session persistence.

pub mod acp;
pub mod agent;
pub mod approval;
pub mod batch;
pub mod checkpoint;
pub mod context;
pub mod headers;
pub mod hooks;
pub mod memory;
pub mod permissions;
pub mod redact;
pub mod rpc;
pub mod rules;
pub mod skill_tool;
pub mod statusline;
pub mod subagent;
pub mod telemetry;
pub mod worktree;

use std::path::PathBuf;

use perturn_auth::{ApprovalPolicy, Config};
use perturn_llm::ProviderPolicy;
use perturn_protocol::TurnMode;
use thiserror::Error;

pub use acp::{ACP_PROTOCOL_VERSION, AcpServer, AcpSlashCommand, run_acp_stdio, run_acp_streams};
pub use agent::{AgentSession, SessionOptions, discover_models};
pub use approval::{
    ApprovalEngine, ApprovalOutcome, ApprovalOverrideResolver, ToolApprovalOverride,
};
pub use batch::{
    BatchItemResult, BatchRunReport, BatchRuntime, BatchTaskSpec, BatchTasksFile, BatchTool,
    DEFAULT_BATCH_CONCURRENCY, DEFAULT_BATCH_TASK_STEPS, MAX_BATCH_CONCURRENCY,
    MAX_BATCH_TASK_STEPS, MAX_BATCH_TASKS,
};
pub use checkpoint::{CheckpointManager, CheckpointRecord, FileSnapshot, RewindReport};
pub use context::{
    DEFAULT_AUTO_COMPACT_THRESHOLD_PCT, compute_context_budget, estimate_context_window,
    format_budget_report, should_auto_compact,
};
pub use headers::{
    SubagentHeaderMeta, derive_agentdox_scope, derive_workspace_origin, perturn_router_headers,
    perturn_router_headers_full,
};
pub use hooks::{AgentHook, BeforeToolOutcome, BeforeTurnOutcome, HookRegistry, PreCompactOutcome};
pub use memory::{
    MemoryEntry, MemoryForgetTool, MemoryKind, MemorySaveTool, MemoryScope, MemoryStore,
};
pub use permissions::{
    PermissionRulesConfig, RuleVerdict, evaluate_tool_call, is_high_risk_path,
    is_high_risk_tool_call,
};
pub use redact::{RedactOutcome, RedactionHit, SecretRedactor};
pub use rpc::{run_rpc_stdio, run_rpc_stream};
pub use rules::{DiscoveredSkill, LoadedRule, PathScopedRule, RulesAndSkills};
pub use skill_tool::LoadSkillTool;
pub use statusline::{
    DEFAULT_STATUSLINE_TIMEOUT_MS, MAX_STATUSLINE_CHARS, StatuslineContext, render_statusline,
    render_statusline_with_timeout, sanitize_statusline_output,
};
pub use subagent::{SubagentResult, SubagentRuntime, SubagentSpec, TaskTool, TasksTool};
pub use telemetry::{
    EvalCase, EvalCaseResult, EvalReport, EvalSpec, EvalTranscript, OtlpTracer, SpanRecord,
    evaluate_transcript, format_eval_report,
};
pub use worktree::{
    WorktreeEntry, WorktreeHandle, create_isolated_worktree, diff_worktree, diff_worktree_full,
    list_worktrees, merge_worktree_into_main, prune_perturn_worktrees, remove_worktree,
    resolve_worktree_target, worktree_changed_files, worktree_diff_stat,
};

/// Runtime configuration for launching an agent session.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub workspace: PathBuf,
    pub config: Config,
    pub provider_policy: ProviderPolicy,
    pub default_mode: TurnMode,
}

impl AgentConfig {
    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.config.approval_policy
    }
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("LLM error: {0}")]
    Llm(#[from] perturn_llm::LlmError),
    #[error("tool error: {0}")]
    Tool(#[from] perturn_tools::ToolError),
    #[error("session error: {0}")]
    Session(#[from] perturn_session::SessionError),
    #[error("turn aborted")]
    Aborted,
}
