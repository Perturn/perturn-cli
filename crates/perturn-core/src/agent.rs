//! Streaming multi-turn agent loop (`AgentSession`) with parallel read-only tool dispatch,
//! structured approvals, `TurnMode` enforcement, steering, cancellation, and SQLite persistence.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::future::join_all;
use perturn_auth::{ApprovalPolicy, LocalDlpConfig};
use perturn_llm::{LlmProvider, LlmRequest, StreamEvent, ToolDeclaration};
use perturn_protocol::{
    AgentEvent, AttentionState, ContentBlock, ContextBudget, Message, NotifyLevel, ReasoningEffort,
    Role, TokenUsage, ToolImageAttachment, ToolResultContent, TurnMode, UiRequest, WireProtocol,
};
use perturn_session::{SessionSummary, SqliteSessionStore};
use perturn_tools::{ToolContext, ToolOutput, ToolRegistry, UiPromptHandler, summarize_tool_call};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::CoreError;
use crate::approval::{ApprovalEngine, ApprovalOutcome, ApprovalOverrideResolver};
use crate::batch::{BatchRuntime, BatchTool};
use crate::checkpoint::{CheckpointManager, CheckpointRecord, RewindReport};
use crate::context::{
    compute_context_budget, estimate_context_window, estimate_messages_bytes, should_auto_compact,
};
use crate::headers::{SubagentHeaderMeta, perturn_router_headers_with_chat};
use crate::hooks::HookRegistry;
use crate::memory::{MemoryForgetTool, MemorySaveTool, MemoryStore};
use crate::permissions::{
    PermissionRulesConfig, RuleVerdict, evaluate_tool_call, is_high_risk_tool_call,
};
use crate::redact::SecretRedactor;
use crate::rules::RulesAndSkills;
use crate::skill_tool::LoadSkillTool;
use crate::subagent::{SubagentRuntime, TaskTool, TasksTool};
use crate::telemetry::OtlpTracer;

/// Options for creating an [`AgentSession`].
pub struct SessionOptions {
    pub workspace: PathBuf,
    pub home_dir: Option<PathBuf>,
    pub provider: String,
    pub wire: WireProtocol,
    pub model: String,
    pub approval_policy: ApprovalPolicy,
    pub max_steps_per_turn: usize,
    pub headless: bool,
    pub system_prompt_extra: Option<String>,
    pub ui_handler: Option<Arc<dyn UiPromptHandler>>,
    pub session_id: Option<Uuid>,
    pub enable_subagents: bool,
    pub auto_compact_threshold_pct: u8,
    pub subagent_meta: Option<SubagentHeaderMeta>,
}

/// Live agent session coordinating LLM streaming, tools, approvals, rules/skills,
/// subagents, context compaction, steering, and persistence.
pub struct AgentSession {
    session_id: Uuid,
    opts: SessionOptions,
    llm: Arc<dyn LlmProvider>,
    tools: Arc<ToolRegistry>,
    store: Arc<SqliteSessionStore>,
    approvals: ApprovalEngine,
    base_tool_ctx: ToolContext,
    history: Vec<Message>,
    steer_queue: Arc<Mutex<Vec<String>>>,
    rules: RulesAndSkills,
    subagents: Option<Arc<SubagentRuntime>>,
    batch_runtime: Option<Arc<BatchRuntime>>,
    hooks: HookRegistry,
    checkpoints: CheckpointManager,
    memory: Arc<MemoryStore>,
    permission_rules: PermissionRulesConfig,
    plugin_prompt_extra: Option<String>,
    tracer: OtlpTracer,
    turn_system_note: Option<String>,
    session_start_note: Option<String>,
    session_started_notified: bool,
    reasoning_effort: Option<ReasoningEffort>,
    fast_model: Option<String>,
    redactor: SecretRedactor,
    chat_mode: bool,
}

impl AgentSession {
    /// Starts a new session or resumes an existing one from `store`.
    #[allow(clippy::too_many_lines)]
    pub fn open(
        opts: SessionOptions,
        llm: Arc<dyn LlmProvider>,
        tools: Arc<ToolRegistry>,
        store: Arc<SqliteSessionStore>,
    ) -> Result<Self, CoreError> {
        let workspace_str = opts.workspace.to_string_lossy().into_owned();
        let (session_id, history) = if let Some(existing_id) = opts.session_id {
            if store.get_session(existing_id)?.is_none() {
                return Err(CoreError::Session(perturn_session::SessionError::NotFound(
                    existing_id,
                )));
            }
            let entries = store.list_entries(existing_id, None, None)?;
            (
                existing_id,
                entries.into_iter().map(|e| e.message).collect(),
            )
        } else {
            let created = store.create_session(
                &workspace_str,
                "New session",
                &format!("{}/{}", opts.provider, opts.model),
                None,
            )?;
            (created.id, Vec::new())
        };

        let mut base_tool_ctx = ToolContext::new(opts.workspace.clone(), TurnMode::Agent);
        base_tool_ctx.ui_handler.clone_from(&opts.ui_handler);

        let is_perturn = opts.provider.eq_ignore_ascii_case("perturn");
        let redactor = SecretRedactor::for_provider(&LocalDlpConfig::default(), is_perturn);

        let rules = RulesAndSkills::discover(&opts.workspace, opts.home_dir.as_deref());
        tools.register(Arc::new(LoadSkillTool::new(Arc::new(rules.clone()))));
        let hooks = HookRegistry::new();
        let (subagents, batch_runtime) = if opts.enable_subagents {
            let rt = Arc::new(
                SubagentRuntime::new(
                    session_id,
                    opts.workspace.clone(),
                    opts.home_dir.clone(),
                    opts.provider.clone(),
                    opts.wire,
                    opts.model.clone(),
                    Arc::clone(&llm),
                    Arc::clone(&tools),
                    Arc::clone(&store),
                )
                .with_hooks(hooks.clone())
                .with_approval_policy(opts.approval_policy),
            );
            rt.set_sandbox_mode(base_tool_ctx.sandbox_mode);
            rt.set_permission_rules(PermissionRulesConfig::default());
            rt.set_redactor(Some(redactor.clone()));
            tools.register(Arc::new(TaskTool::new(Arc::clone(&rt))));
            tools.register(Arc::new(TasksTool::new(Arc::clone(&rt))));

            let batch_rt = Arc::new(
                BatchRuntime::new(
                    session_id,
                    opts.workspace.clone(),
                    opts.home_dir.clone(),
                    opts.provider.clone(),
                    opts.wire,
                    opts.model.clone(),
                    Arc::clone(&llm),
                    Arc::clone(&tools),
                    Arc::clone(&store),
                )
                .with_hooks(hooks.clone())
                .with_approval_policy(opts.approval_policy),
            );
            batch_rt.set_sandbox_mode(base_tool_ctx.sandbox_mode);
            batch_rt.set_permission_rules(PermissionRulesConfig::default());
            batch_rt.set_redactor(Some(redactor.clone()));
            tools.register(Arc::new(BatchTool::new(Arc::clone(&batch_rt))));

            (Some(rt), Some(batch_rt))
        } else {
            (None, None)
        };

        let checkpoints_home = opts
            .home_dir
            .clone()
            .unwrap_or_else(|| opts.workspace.join(".perturn"));
        let checkpoints = CheckpointManager::new(&checkpoints_home, &session_id.to_string());
        let memory = Arc::new(MemoryStore::new(&checkpoints_home, &opts.workspace));
        tools.register(Arc::new(MemorySaveTool::new(Arc::clone(&memory))));
        tools.register(Arc::new(MemoryForgetTool::new(Arc::clone(&memory))));

        let approvals = ApprovalEngine::new(opts.approval_policy);
        Ok(Self {
            session_id,
            opts,
            llm,
            tools,
            store,
            approvals,
            base_tool_ctx,
            history,
            steer_queue: Arc::new(Mutex::new(Vec::new())),
            rules,
            subagents,
            batch_runtime,
            hooks,
            checkpoints,
            memory,
            permission_rules: PermissionRulesConfig::default(),
            plugin_prompt_extra: None,
            tracer: OtlpTracer::from_env(),
            turn_system_note: None,
            session_start_note: None,
            session_started_notified: false,
            reasoning_effort: None,
            fast_model: None,
            redactor,
            chat_mode: false,
        })
    }

    /// Enables or disables Chat mode (non-project conversation: no workspace coding prompt,
    /// no workspace rules/memory injection, and no `X-Agentdox-Scope`/`X-Agentdox-Origin` headers).
    pub fn set_chat_mode(&mut self, enabled: bool) {
        self.chat_mode = enabled;
    }

    /// Restricts the active tool registry to the named allowlist (dropping any built-ins,
    /// subagent tools, batch tools, skills, or memory tools not in `allowlist`).
    pub fn restrict_tools(&mut self, allowlist: &[String]) {
        self.tools
            .retain(|name| allowlist.iter().any(|allowed| allowed == name));
        if !allowlist.iter().any(|a| a == "task" || a == "tasks") {
            self.subagents = None;
        }
        if !allowlist.iter().any(|a| a == "batch") {
            self.batch_runtime = None;
        }
    }

    pub const fn session_id(&self) -> Uuid {
        self.session_id
    }

    pub fn provider(&self) -> &str {
        &self.opts.provider
    }

    pub fn model(&self) -> &str {
        &self.opts.model
    }

    pub fn workspace(&self) -> &Path {
        &self.opts.workspace
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.opts.model = model.into();
        if let Some(sub) = &self.subagents {
            sub.set_model(self.opts.model.clone());
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_model(self.opts.model.clone());
        }
    }

    pub const fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.reasoning_effort = effort;
        if let Some(batch) = &self.batch_runtime {
            batch.set_reasoning_effort(effort);
        }
    }

    pub fn set_fast_model(&mut self, model: Option<String>) {
        self.fast_model = model.and_then(|m| {
            let trimmed = m.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        });
        if let Some(batch) = &self.batch_runtime {
            batch.set_fast_model(self.fast_model.clone());
        }
    }

    pub fn set_local_dlp(&mut self, config: &LocalDlpConfig) {
        let is_perturn = self.opts.provider.eq_ignore_ascii_case("perturn");
        self.redactor = SecretRedactor::for_provider(config, is_perturn);
        if let Some(sub) = &self.subagents {
            sub.set_redactor(Some(self.redactor.clone()));
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_redactor(Some(self.redactor.clone()));
        }
    }

    pub fn disable_local_dlp(&mut self) {
        self.redactor = SecretRedactor::disabled();
        if let Some(sub) = &self.subagents {
            sub.set_redactor(Some(self.redactor.clone()));
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_redactor(Some(self.redactor.clone()));
        }
    }

    pub(crate) fn set_redactor(&mut self, redactor: SecretRedactor) {
        self.redactor.clone_from(&redactor);
        if let Some(sub) = &self.subagents {
            sub.set_redactor(Some(redactor.clone()));
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_redactor(Some(redactor));
        }
    }

    pub(crate) fn attach_hooks(&mut self, hooks: HookRegistry) {
        self.hooks = hooks;
    }

    pub const fn is_redaction_active(&self) -> bool {
        self.redactor.is_enabled()
    }

    fn checkpoints_home(&self) -> PathBuf {
        self.opts
            .home_dir
            .clone()
            .unwrap_or_else(|| self.opts.workspace.join(".perturn"))
    }

    /// Forks the active SQLite session into a new branch and switches this [`AgentSession`] onto it.
    pub fn fork_current_session(
        &mut self,
        title: Option<&str>,
    ) -> Result<SessionSummary, CoreError> {
        let forked = self.store.fork_session(self.session_id, None, title)?;
        let sandbox_mode = self.base_tool_ctx.sandbox_mode;
        self.session_id = forked.id;
        self.base_tool_ctx = self.base_tool_ctx.with_sandbox_mode(sandbox_mode);
        self.session_started_notified = false;
        self.session_start_note = None;
        self.turn_system_note = None;
        let checkpoints_home = self.checkpoints_home();
        self.checkpoints = CheckpointManager::new(&checkpoints_home, &self.session_id.to_string());
        if let Some(sub) = &self.subagents {
            sub.set_parent_session_id(self.session_id);
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_parent_session_id(self.session_id);
        }
        Ok(forked)
    }

    /// Renders the current session transcript into a clean Markdown document for `/export`.
    pub fn export_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# Perturn Session `{}`", self.session_id);
        let _ = writeln!(out, "- **Workspace:** `{}`", self.opts.workspace.display());
        let _ = writeln!(
            out,
            "- **Model:** `{}/{}`",
            self.opts.provider, self.opts.model
        );
        if let Some(effort) = self.reasoning_effort {
            let _ = writeln!(out, "- **Reasoning Effort:** `{effort}`");
        }
        let _ = writeln!(out, "- **Messages:** {}\n", self.history.len());
        for msg in &self.history {
            let role = match msg.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
                Role::Tool => "Tool",
                Role::System => "System",
            };
            let _ = writeln!(out, "## {role}\n");
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        let _ = writeln!(out, "{text}\n");
                    }
                    ContentBlock::Thinking { text, .. } if !text.trim().is_empty() => {
                        let _ = writeln!(
                            out,
                            "<details><summary>Thinking</summary>\n\n{text}\n\n</details>\n"
                        );
                    }
                    ContentBlock::Thinking { .. } => {}
                    ContentBlock::Image { media_type, .. } => {
                        let _ = writeln!(out, "_[Image attachment: {media_type}]_\n");
                    }
                    ContentBlock::ToolUse { name, input, .. } => {
                        let _ = writeln!(out, "**Tool call:** `{name}`\n```json\n{input}\n```\n");
                    }
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => {
                        let label = if *is_error {
                            "Tool error"
                        } else {
                            "Tool output"
                        };
                        let body: String = content
                            .iter()
                            .map(|c| match c {
                                ToolResultContent::Text { text } => text.as_str(),
                                ToolResultContent::Image { .. } => "[image]",
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let _ = writeln!(out, "**{label}:**\n```\n{body}\n```\n");
                    }
                }
            }
        }
        out
    }

    /// Queries the active LLM provider for available model IDs (`GET /v1/models`) and merges them
    /// with provider defaults (always preserving `"auto"` first for Perturn).
    pub async fn list_models(&self) -> Vec<String> {
        discover_models(&self.opts.provider, &self.opts.model, self.llm.as_ref()).await
    }

    /// Computes the current prompt-anatomy [`ContextBudget`] for `mode`.
    pub fn context_budget(&self, mode: &TurnMode) -> ContextBudget {
        let base_sys = self.build_base_system_prompt(mode);
        let rules_text = self.rules.render_prompt_section();
        let tools = self.tool_declarations_for_mode(mode);
        let window = estimate_context_window(&self.opts.model);
        compute_context_budget(&base_sys, &rules_text, &tools, &self.history, window)
    }

    pub fn rules(&self) -> &RulesAndSkills {
        &self.rules
    }

    pub fn hooks(&self) -> &HookRegistry {
        &self.hooks
    }

    pub fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    pub fn store(&self) -> &Arc<SqliteSessionStore> {
        &self.store
    }

    pub fn batch_runtime(&self) -> Option<Arc<BatchRuntime>> {
        self.batch_runtime.clone()
    }

    pub const fn sandbox_mode(&self) -> perturn_tools::SandboxMode {
        self.base_tool_ctx.sandbox_mode
    }

    pub const fn approval_policy(&self) -> ApprovalPolicy {
        self.opts.approval_policy
    }

    pub fn set_sandbox_mode(&mut self, mode: perturn_tools::SandboxMode) {
        self.base_tool_ctx.sandbox_mode = mode;
        if let Some(sub) = &self.subagents {
            sub.set_sandbox_mode(mode);
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_sandbox_mode(mode);
        }
    }

    /// Fires `on_stop` lifecycle hooks when a session shuts down cleanly.
    pub async fn notify_stop(&self, reason: &str) {
        self.hooks
            .run_on_stop(&self.session_id.to_string(), reason)
            .await;
    }

    pub fn set_ui_handler(&mut self, handler: Option<Arc<dyn UiPromptHandler>>) {
        self.opts.ui_handler.clone_from(&handler);
        self.base_tool_ctx.ui_handler = handler;
    }

    pub fn messages(&self) -> &[Message] {
        &self.history
    }

    /// Registers a dynamic per-tool approval override resolver (e.g. MCP per-tool Allow/Ask/Deny policies).
    pub fn set_approval_override(&mut self, resolver: ApprovalOverrideResolver) {
        let policy = self.opts.approval_policy;
        self.approvals =
            ApprovalEngine::new(policy).with_override_resolver(Some(Arc::clone(&resolver)));
        if let Some(sub) = &self.subagents {
            sub.set_approval_override(Some(Arc::clone(&resolver)));
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_approval_override(Some(resolver));
        }
    }

    pub fn set_permission_rules(&mut self, rules: PermissionRulesConfig) {
        self.permission_rules.clone_from(&rules);
        if let Some(sub) = &self.subagents {
            sub.set_permission_rules(rules.clone());
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_permission_rules(rules);
        }
    }

    pub fn set_plugin_prompt_extra(&mut self, extra: Option<String>) {
        self.plugin_prompt_extra = extra;
    }

    pub fn checkpoints(&self) -> Vec<CheckpointRecord> {
        self.checkpoints.list_checkpoints()
    }

    /// Rewinds workspace files and/or in-memory conversation history back to `checkpoint_id`.
    pub fn rewind_to(
        &mut self,
        checkpoint_id: &str,
        restore_files: bool,
        restore_messages: bool,
    ) -> Result<(Option<RewindReport>, Option<usize>), String> {
        let target = self
            .checkpoints
            .list_checkpoints()
            .into_iter()
            .find(|c| c.id == checkpoint_id)
            .ok_or_else(|| format!("checkpoint '{checkpoint_id}' not found"))?;
        let file_report = if restore_files {
            Some(
                self.checkpoints
                    .rewind_files(checkpoint_id, &self.opts.workspace)?,
            )
        } else {
            None
        };
        let truncated_msgs = if restore_messages && target.message_count <= self.history.len() {
            self.history.truncate(target.message_count);
            Some(self.history.len())
        } else {
            None
        };
        Ok((file_report, truncated_msgs))
    }

    pub fn memory_store(&self) -> &Arc<MemoryStore> {
        &self.memory
    }

    /// Returns a shared handle to the mid-turn steer queue so UI tasks can steer while a turn runs.
    pub fn steer_handle(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.steer_queue)
    }

    /// Queues a steering message to be injected between tool steps without aborting the turn.
    pub fn steer(&self, message: impl Into<String>) {
        if let Ok(mut q) = self.steer_queue.lock() {
            q.push(message.into());
        }
    }

    /// Starts a fresh persisted session in the same workspace and clears in-memory history.
    pub fn new_session(&mut self) -> Result<Uuid, CoreError> {
        let workspace_str = self.opts.workspace.to_string_lossy().into_owned();
        let created = self.store.create_session(
            &workspace_str,
            "New session",
            &format!("{}/{}", self.opts.provider, self.opts.model),
            None,
        )?;
        let sandbox_mode = self.base_tool_ctx.sandbox_mode;
        self.session_id = created.id;
        self.history.clear();
        self.base_tool_ctx = ToolContext::new(self.opts.workspace.clone(), TurnMode::Agent)
            .with_sandbox_mode(sandbox_mode);
        self.base_tool_ctx
            .ui_handler
            .clone_from(&self.opts.ui_handler);
        self.session_started_notified = false;
        self.session_start_note = None;
        self.turn_system_note = None;
        let checkpoints_home = self.checkpoints_home();
        self.checkpoints = CheckpointManager::new(&checkpoints_home, &self.session_id.to_string());
        self.approvals.clear_session_approvals();
        self.rules = RulesAndSkills::discover(&self.opts.workspace, self.opts.home_dir.as_deref());
        if let Some(sub) = &self.subagents {
            sub.set_parent_session_id(self.session_id);
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_parent_session_id(self.session_id);
        }
        if let Ok(mut q) = self.steer_queue.lock() {
            q.clear();
        }
        Ok(self.session_id)
    }

    /// Switches to an existing persisted session and reloads its message history.
    pub fn switch_session(&mut self, id: Uuid) -> Result<(), CoreError> {
        let Some(existing) = self.store.get_session(id)? else {
            return Err(CoreError::Session(perturn_session::SessionError::NotFound(
                id,
            )));
        };
        if existing.is_subagent
            || !workspaces_match(&self.opts.workspace, Path::new(&existing.workspace_path))
        {
            return Err(CoreError::Session(perturn_session::SessionError::NotFound(
                id,
            )));
        }
        let entries = self.store.list_entries(id, None, None)?;
        let sandbox_mode = self.base_tool_ctx.sandbox_mode;
        self.session_id = id;
        self.history = entries.into_iter().map(|e| e.message).collect();
        self.base_tool_ctx = ToolContext::new(self.opts.workspace.clone(), TurnMode::Agent)
            .with_sandbox_mode(sandbox_mode);
        self.base_tool_ctx
            .ui_handler
            .clone_from(&self.opts.ui_handler);
        self.session_started_notified = false;
        self.session_start_note = None;
        self.turn_system_note = None;
        let checkpoints_home = self.checkpoints_home();
        self.checkpoints = CheckpointManager::new(&checkpoints_home, &self.session_id.to_string());
        self.approvals.clear_session_approvals();
        self.rules = RulesAndSkills::discover(&self.opts.workspace, self.opts.home_dir.as_deref());
        if let Some(sub) = &self.subagents {
            sub.set_parent_session_id(self.session_id);
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_parent_session_id(self.session_id);
        }
        if let Ok(mut q) = self.steer_queue.lock() {
            q.clear();
        }
        Ok(())
    }

    /// Summarizes older conversation turns into a compact checkpoint using the active model.
    /// Returns `Ok(Some((messages_before, messages_after)))` when compaction ran, or `Ok(None)` if
    /// history is already short or blocked by a `pre_compact` hook.
    pub async fn compact_history(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<Option<(usize, usize)>, CoreError> {
        match self.compact_history_detailed(cancel).await? {
            CompactOutcome::Compacted(before, after) => Ok(Some((before, after))),
            CompactOutcome::TooShort | CompactOutcome::Blocked => Ok(None),
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn compact_history_detailed(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<CompactOutcome, CoreError> {
        const KEEP_RECENT: usize = 4;
        if self.history.len() <= KEEP_RECENT + 1 {
            return Ok(CompactOutcome::TooShort);
        }
        let before = self.history.len();
        let split_at = before - KEEP_RECENT;
        let older = &self.history[..split_at];

        let used_tokens = estimate_messages_bytes(&self.history) / 4;
        let pre_compact = self
            .hooks
            .run_pre_compact(&self.session_id.to_string(), before, used_tokens)
            .await;
        if pre_compact.block_reason.is_some() {
            return Ok(CompactOutcome::Blocked);
        }

        let mut transcript = String::new();
        for msg in older {
            let role = format!("{:?}", msg.role);
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        let _ = writeln!(transcript, "[{role}] {text}");
                    }
                    ContentBlock::ToolUse { name, input, .. } => {
                        let _ = writeln!(transcript, "[tool_call] {name}({input})");
                    }
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => {
                        let snippet: String = content
                            .iter()
                            .map(|c| match c {
                                ToolResultContent::Text { text } => text.as_str(),
                                ToolResultContent::Image { .. } => "[image]",
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        let truncated: String = snippet.chars().take(400).collect();
                        let tag = if *is_error { "tool_err" } else { "tool_ok" };
                        let _ = writeln!(transcript, "[{tag}] {truncated}");
                    }
                    ContentBlock::Thinking { .. } | ContentBlock::Image { .. } => {}
                }
            }
        }

        let extra_headers = if self.opts.provider.eq_ignore_ascii_case("perturn") {
            perturn_router_headers_with_chat(
                &self.session_id.to_string(),
                &self.opts.workspace,
                self.opts.headless,
                self.opts.subagent_meta.as_ref(),
                self.chat_mode,
            )
        } else {
            BTreeMap::new()
        };

        let compact_model = self
            .fast_model
            .clone()
            .unwrap_or_else(|| self.opts.model.clone());
        let mut compact_sys = "Summarize the conversation history below into a concise, factual working memory for continuing the coding task. Preserve file paths, decisions, errors, and open TODOs.".to_string();
        if let Some(extra) = pre_compact.custom_instructions
            && !extra.trim().is_empty()
        {
            compact_sys.push_str("\n\nAdditional compaction instructions:\n");
            compact_sys.push_str(extra.trim());
        }
        let req = LlmRequest {
            provider: self.opts.provider.clone(),
            wire: self.opts.wire,
            model: compact_model,
            system_prompt: compact_sys,
            messages: vec![Message::user_text(transcript)],
            tools: Vec::new(),
            max_tokens: Some(1024),
            extra_headers,
            reasoning_effort: Some(ReasoningEffort::Off),
        };

        let (noop_tx, _noop_rx) = mpsc::unbounded_channel();
        let step = self
            .stream_one_step("compact", &req, &cancel, &noop_tx)
            .await?;
        let summary_text = if step.assistant_text.trim().is_empty() {
            "Previous turns compacted.".to_string()
        } else {
            step.assistant_text.trim().to_string()
        };

        let before_bytes = estimate_messages_bytes(&self.history);
        let mut new_history = Vec::with_capacity(KEEP_RECENT + 1);
        new_history.push(Message::user_text(format!(
            "[Compacted earlier conversation summary]\n{summary_text}"
        )));
        new_history.extend_from_slice(&self.history[split_at..]);
        let after_bytes = estimate_messages_bytes(&new_history);
        let bytes_saved = before_bytes.saturating_sub(after_bytes);
        let up_to_seq = i64::try_from(split_at).unwrap_or(0);
        let _ =
            self.store
                .record_compaction(self.session_id, up_to_seq, &summary_text, bytes_saved);
        let after = new_history.len();
        self.history = new_history;
        self.hooks
            .run_post_compact(&self.session_id.to_string(), before, after, &summary_text)
            .await;
        Ok(CompactOutcome::Compacted(before, after))
    }

    /// Runs one user turn to settlement, streaming [`AgentEvent`]s to `events_tx`.
    /// Returns the final assistant text produced during this turn.
    pub async fn run_turn(
        &mut self,
        user_text: &str,
        mode: TurnMode,
        cancel: CancellationToken,
        events_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<String, CoreError> {
        self.run_turn_with_blocks(
            vec![ContentBlock::Text {
                text: user_text.to_string(),
            }],
            mode,
            cancel,
            events_tx,
        )
        .await
    }

    /// Runs one user turn with arbitrary multimodal content blocks (text + resized images).
    #[allow(clippy::too_many_lines)]
    pub async fn run_turn_with_blocks(
        &mut self,
        user_blocks: Vec<ContentBlock>,
        mode: TurnMode,
        cancel: CancellationToken,
        events_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<String, CoreError> {
        let turn_id = Uuid::now_v7().to_string();
        let _ = events_tx.send(AgentEvent::TurnStarted {
            turn_id: turn_id.clone(),
            mode: mode.clone(),
        });
        let _ = events_tx.send(AgentEvent::AttentionChanged {
            state: AttentionState::Working,
        });

        // Fire `session_start` hooks once per session before the first turn.
        if !self.session_started_notified {
            self.session_started_notified = true;
            let ws_str = self.opts.workspace.to_string_lossy().into_owned();
            self.session_start_note = self
                .hooks
                .run_session_start(&self.session_id.to_string(), &ws_str)
                .await;
        }

        // Run `before_turn` hooks before mutating history or invoking the LLM.
        let user_preview = user_blocks
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let pre_turn = self
            .hooks
            .run_before_turn(&turn_id, user_preview, &mode)
            .await;
        if let Some(reason) = pre_turn.block_reason {
            let _ = events_tx.send(AgentEvent::Error {
                message: format!("turn blocked by hook: {reason}"),
                retryable: false,
            });
            let _ = events_tx.send(AgentEvent::AttentionChanged {
                state: AttentionState::Idle,
            });
            let _ = events_tx.send(AgentEvent::TurnSettled {
                turn_id: turn_id.clone(),
                usage: TokenUsage::default(),
                aborted: true,
            });
            self.hooks
                .run_after_turn(&turn_id, "", &TokenUsage::default(), true)
                .await;
            return Ok(String::new());
        }
        self.turn_system_note = match (&self.session_start_note, pre_turn.system_note) {
            (Some(s), Some(t)) => Some(format!("{s}\n{t}")),
            (Some(s), None) => Some(s.clone()),
            (None, t) => t,
        };

        // Auto-title fresh sessions from the first user text block.
        if self.history.is_empty() {
            let first_text = user_blocks
                .iter()
                .find_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .unwrap_or("New session");
            let title: String = first_text
                .lines()
                .next()
                .unwrap_or("New session")
                .trim()
                .chars()
                .take(72)
                .collect();
            if !title.is_empty() {
                let _ = self.store.set_title(self.session_id, &title);
            }
        }

        let user_msg = Message {
            role: Role::User,
            content: user_blocks,
            timestamp: Some(chrono::Utc::now()),
        };
        self.push_message(user_msg, None)?;

        let mut turn_usage = TokenUsage::default();
        let mut final_text = String::new();
        let mut aborted = false;
        let mut auto_compact_blocked = false;

        let mut turn_ctx = self.base_tool_ctx.with_turn_mode(mode.clone());
        turn_ctx.cancel = cancel.clone();

        if let Some(sub) = &self.subagents {
            sub.set_events_sink(Some(events_tx.clone()));
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_events_sink(Some(events_tx.clone()));
        }

        for _step in 0..self.opts.max_steps_per_turn {
            if cancel.is_cancelled() {
                aborted = true;
                break;
            }

            // Drain any mid-turn steer messages before the next LLM step.
            self.drain_steer_messages()?;

            // Automatic summarization compaction when approaching the context window ceiling.
            let pre_budget = self.context_budget(&mode);
            if !auto_compact_blocked
                && should_auto_compact(
                    &pre_budget,
                    self.opts.auto_compact_threshold_pct,
                    self.history.len(),
                )
            {
                let before_bytes = estimate_messages_bytes(&self.history);
                match self.compact_history_detailed(cancel.clone()).await {
                    Ok(CompactOutcome::Compacted(before_msgs, after_msgs)) => {
                        let after_bytes = estimate_messages_bytes(&self.history);
                        let summary = self
                            .history
                            .first()
                            .and_then(|m| {
                                m.content.iter().find_map(|b| match b {
                                    ContentBlock::Text { text } => Some(text.clone()),
                                    _ => None,
                                })
                            })
                            .unwrap_or_default();
                        let _ = events_tx.send(AgentEvent::CompactionFinished {
                            messages_before: before_msgs,
                            messages_after: after_msgs,
                            bytes_saved: before_bytes.saturating_sub(after_bytes),
                            summary,
                        });
                    }
                    Ok(CompactOutcome::Blocked) => {
                        auto_compact_blocked = true;
                    }
                    Ok(CompactOutcome::TooShort) | Err(_) => {}
                }
            }

            let req = self.build_llm_request(&mode);
            let step_result = self
                .stream_one_step(&turn_id, &req, &cancel, events_tx)
                .await;

            let step = match step_result {
                Ok(s) => s,
                Err(CoreError::Aborted) => {
                    aborted = true;
                    break;
                }
                Err(err) => {
                    if let Some(sub) = &self.subagents {
                        sub.set_events_sink(None);
                    }
                    if let Some(batch) = &self.batch_runtime {
                        batch.set_events_sink(None);
                    }
                    self.turn_system_note = None;
                    self.hooks
                        .run_after_turn(&turn_id, &final_text, &turn_usage, false)
                        .await;
                    let _ = events_tx.send(AgentEvent::Error {
                        message: err.to_string(),
                        retryable: false,
                    });
                    let _ = events_tx.send(AgentEvent::AttentionChanged {
                        state: AttentionState::Idle,
                    });
                    let _ = events_tx.send(AgentEvent::TurnSettled {
                        turn_id,
                        usage: turn_usage,
                        aborted: false,
                    });
                    return Err(err);
                }
            };

            accumulate_usage(&mut turn_usage, &step.usage);
            if !step.assistant_text.is_empty() {
                final_text.clone_from(&step.assistant_text);
            }

            let assistant_msg = Message {
                role: Role::Assistant,
                content: step.blocks,
                timestamp: Some(chrono::Utc::now()),
            };
            self.push_message(assistant_msg, Some(&step.usage))?;

            let post_budget = self.context_budget(&mode);
            let used_tokens = if step.usage.input_tokens > 0 || step.usage.output_tokens > 0 {
                step.usage.input_tokens + step.usage.output_tokens
            } else {
                post_budget.estimated_tokens
            };
            let _ = events_tx.send(AgentEvent::ContextUsage {
                used_tokens,
                window_tokens: post_budget.window_tokens,
            });

            if step.tool_calls.is_empty() {
                break;
            }

            // Lazily activate any path-scoped or subdirectory `AGENTS.md`/`CLAUDE.md` rules
            // for workspace files touched by this tool batch.
            for call in &step.tool_calls {
                if matches!(call.name.as_str(), "read" | "edit" | "write")
                    && let Some(raw_path) = call.input.get("path").and_then(Value::as_str)
                {
                    let rel = turn_ctx
                        .resolve_workspace_path(raw_path)
                        .map_or_else(|_| raw_path.to_string(), |p| turn_ctx.display_rel(&p));
                    let _ = self.rules.activate_for_path(&rel);
                } else if call.name == "apply_patch"
                    && let Some(patch_text) = call.input.get("patch").and_then(Value::as_str)
                {
                    for raw_path in
                        perturn_tools::patch::extract_patch_paths(patch_text).unwrap_or_default()
                    {
                        let rel = turn_ctx
                            .resolve_workspace_path(&raw_path)
                            .map_or(raw_path, |p| turn_ctx.display_rel(&p));
                        let _ = self.rules.activate_for_path(&rel);
                    }
                }
            }

            let tool_results = self
                .execute_tool_batch(&turn_id, step.tool_calls, &turn_ctx, events_tx)
                .await;
            let tool_msg = Message {
                role: Role::Tool,
                content: tool_results,
                timestamp: Some(chrono::Utc::now()),
            };
            self.push_message(tool_msg, None)?;
        }

        if let Some(sub) = &self.subagents {
            sub.set_events_sink(None);
        }
        if let Some(batch) = &self.batch_runtime {
            batch.set_events_sink(None);
        }
        self.turn_system_note = None;

        self.hooks
            .run_after_turn(&turn_id, &final_text, &turn_usage, aborted)
            .await;
        let _ = events_tx.send(AgentEvent::AttentionChanged {
            state: AttentionState::Idle,
        });
        let _ = events_tx.send(AgentEvent::TurnSettled {
            turn_id,
            usage: turn_usage,
            aborted,
        });
        Ok(final_text)
    }

    fn push_message(&mut self, msg: Message, usage: Option<&TokenUsage>) -> Result<(), CoreError> {
        self.store.append_message(self.session_id, &msg, usage)?;
        self.history.push(msg);
        Ok(())
    }

    fn drain_steer_messages(&mut self) -> Result<(), CoreError> {
        let queued: Vec<String> = self
            .steer_queue
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for text in queued {
            self.push_message(Message::user_text(text), None)?;
        }
        Ok(())
    }

    fn tool_declarations_for_mode(&self, mode: &TurnMode) -> Vec<ToolDeclaration> {
        self.tools
            .specs_for_mode(mode)
            .into_iter()
            .map(|s| ToolDeclaration {
                name: s.name,
                description: s.description,
                input_schema: s.input_schema,
            })
            .collect()
    }

    fn build_llm_request(&self, mode: &TurnMode) -> LlmRequest {
        let tools = self.tool_declarations_for_mode(mode);

        let extra_headers = if self.opts.provider.eq_ignore_ascii_case("perturn") {
            perturn_router_headers_with_chat(
                &self.session_id.to_string(),
                &self.opts.workspace,
                self.opts.headless,
                self.opts.subagent_meta.as_ref(),
                self.chat_mode,
            )
        } else {
            BTreeMap::new()
        };

        LlmRequest {
            provider: self.opts.provider.clone(),
            wire: self.opts.wire,
            model: self.opts.model.clone(),
            system_prompt: self.build_system_prompt(mode),
            messages: self.history.clone(),
            tools,
            max_tokens: None,
            extra_headers,
            reasoning_effort: self.reasoning_effort,
        }
    }

    fn build_base_system_prompt(&self, mode: &TurnMode) -> String {
        if self.chat_mode {
            let mut prompt = String::from(
                "You are Perturn, a helpful AI assistant. \
                 This is a Chat, not a project: you have no access to the member's files, folders, or shell commands, only the tools listed in your tool definitions. \
                 When asked to write or change code, write it in your reply for them to copy, and say that a project session can make the change in their files itself.",
            );
            if let Some(extra) = &self.opts.system_prompt_extra
                && !extra.trim().is_empty()
            {
                prompt.push_str("\n\n");
                prompt.push_str(extra);
            }
            return prompt;
        }
        let mut prompt = format!(
            "You are Perturn, an expert AI coding agent operating in workspace: {}.\n\
             Always inspect files with `read`, `grep`, or `glob` before editing. \
             Use `attach_image` whenever the user asks to view, render, or inspect an image or SVG file inline. \
             Keep edits minimal, accurate, and verified with tests when applicable.",
            self.opts.workspace.display()
        );
        match mode {
            TurnMode::Agent => {}
            TurnMode::Ask => {
                prompt.push_str(
                    "\n\nActive turn mode: ASK (read-only). Do not attempt to modify files or run commands. Explain proposed changes clearly.",
                );
            }
            TurnMode::Plan => {
                prompt.push_str(
                    "\n\nActive turn mode: PLAN (read-only). Thoroughly inspect the codebase and write a clear, actionable implementation plan listing target files, design tradeoffs, ordered steps, and verification commands. Do not mutate files until the user switches back to AGENT mode.",
                );
            }
            TurnMode::Edit { allowed_files } => {
                prompt.push_str("\n\nActive turn mode: EDIT (scoped). You may only edit/write these files (no shell commands):\n");
                for f in allowed_files.iter().take(50) {
                    let _ = writeln!(prompt, "- {f}");
                }
            }
        }
        if let Some(extra) = &self.opts.system_prompt_extra
            && !extra.trim().is_empty()
        {
            prompt.push_str("\n\n");
            prompt.push_str(extra);
        }
        prompt
    }

    fn build_system_prompt(&self, mode: &TurnMode) -> String {
        let mut prompt = self.build_base_system_prompt(mode);
        if !self.chat_mode {
            prompt.push_str(&self.rules.render_prompt_section());
            let mem_idx = self.memory.render_prompt_index();
            if !mem_idx.is_empty() {
                prompt.push_str("\n\n");
                prompt.push_str(&mem_idx);
            }
            if let Some(plugin_extra) = &self.plugin_prompt_extra
                && !plugin_extra.trim().is_empty()
            {
                prompt.push_str("\n\n");
                prompt.push_str(plugin_extra);
            }
        }
        if let Some(note) = &self.turn_system_note
            && !note.trim().is_empty()
        {
            prompt.push_str("\n\n");
            prompt.push_str(note);
        }
        prompt
    }

    #[allow(clippy::too_many_lines)]
    async fn stream_one_step(
        &self,
        turn_id: &str,
        req: &LlmRequest,
        cancel: &CancellationToken,
        events_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<StepOutput, CoreError> {
        let mut rx = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CoreError::Aborted),
            res = self.llm.stream(req) => res?,
        };
        let mut text = String::new();
        let mut thinking = String::new();
        let mut thinking_sig: Option<String> = None;
        let mut tool_calls: Vec<PendingToolCall> = Vec::new();
        let mut usage = TokenUsage::default();

        loop {
            let next = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Aborted),
                item = rx.recv() => item,
            };
            let Some(item) = next else { break };
            let ev = item?;
            match ev {
                StreamEvent::TextDelta(delta) => {
                    text.push_str(&delta);
                    let _ = events_tx.send(AgentEvent::MessageDelta {
                        turn_id: turn_id.to_string(),
                        text: delta,
                    });
                }
                StreamEvent::ThinkingDelta(delta) => {
                    thinking.push_str(&delta);
                    let _ = events_tx.send(AgentEvent::ThinkingDelta {
                        turn_id: turn_id.to_string(),
                        text: delta,
                    });
                }
                StreamEvent::ThinkingSignature(sig) => {
                    thinking_sig.get_or_insert_with(String::new).push_str(&sig);
                }
                StreamEvent::ToolCallStart { id, name } => {
                    tool_calls.push(PendingToolCall {
                        id,
                        name,
                        args_json: String::new(),
                    });
                }
                StreamEvent::ToolCallArgsDelta { id, delta } => {
                    if let Some(call) = tool_calls.iter_mut().find(|c| c.id == id) {
                        call.args_json.push_str(&delta);
                    }
                }
                StreamEvent::ToolCallEnd { .. } => {}
                StreamEvent::ResponseMeta {
                    model,
                    tier,
                    cost_usd,
                } => {
                    if let Some(c) = cost_usd {
                        usage.cost_usd = Some(c);
                    }
                    if let Some(m) = model
                        && !m.is_empty()
                    {
                        let _ = events_tx.send(AgentEvent::ModelResolved {
                            model: m,
                            tier,
                            cost_usd,
                        });
                    }
                }
                StreamEvent::Usage(u) => {
                    let prev_cost = usage.cost_usd;
                    usage = u;
                    if usage.cost_usd.is_none() {
                        usage.cost_usd = prev_cost;
                    }
                }
                StreamEvent::Done { .. } => break,
            }
        }

        let mut blocks = Vec::new();
        if !thinking.is_empty() || thinking_sig.is_some() {
            blocks.push(ContentBlock::Thinking {
                text: thinking,
                signature: thinking_sig,
            });
        }
        if !text.is_empty() {
            blocks.push(ContentBlock::Text { text: text.clone() });
        }

        let mut parsed_calls = Vec::with_capacity(tool_calls.len());
        for tc in tool_calls {
            let input: Value = if tc.args_json.trim().is_empty() {
                Value::Object(serde_json::Map::new())
            } else {
                serde_json::from_str(&tc.args_json)
                    .unwrap_or_else(|_| serde_json::json!({ "_raw_arguments": tc.args_json }))
            };
            blocks.push(ContentBlock::ToolUse {
                id: tc.id.clone(),
                name: tc.name.clone(),
                input: input.clone(),
            });
            parsed_calls.push(ParsedToolCall {
                id: tc.id,
                name: tc.name,
                input,
            });
        }

        Ok(StepOutput {
            assistant_text: text,
            blocks,
            tool_calls: parsed_calls,
            usage,
        })
    }

    async fn execute_tool_batch(
        &self,
        turn_id: &str,
        calls: Vec<ParsedToolCall>,
        ctx: &ToolContext,
        events_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Vec<ContentBlock> {
        let all_parallel_safe = calls.iter().all(|c| {
            self.tools.get(&c.name).is_some_and(|t| t.spec().read_only)
                && !self.approvals.needs_approval(&c.name, true)
                && !is_high_risk_tool_call(&c.name, &c.input)
                && !matches!(
                    evaluate_tool_call(&c.name, &c.input, &self.permission_rules),
                    Some(RuleVerdict::Ask | RuleVerdict::Deny)
                )
        });

        if !ctx.cancel.is_cancelled() && all_parallel_safe && calls.len() > 1 {
            let futs = calls
                .into_iter()
                .map(|c| self.execute_one_tool(turn_id, c, ctx, events_tx));
            return join_all(futs).await;
        }

        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            if ctx.cancel.is_cancelled() {
                let _ = events_tx.send(AgentEvent::ToolFinished {
                    turn_id: turn_id.to_string(),
                    tool_use_id: call.id.clone(),
                    name: call.name,
                    is_error: true,
                    duration_ms: 0,
                    diff: None,
                    overflow_path: None,
                    images: Vec::new(),
                });
                results.push(ContentBlock::ToolResult {
                    tool_use_id: call.id,
                    content: vec![ToolResultContent::Text {
                        text: "Tool call aborted".to_string(),
                    }],
                    is_error: true,
                });
                continue;
            }
            results.push(self.execute_one_tool(turn_id, call, ctx, events_tx).await);
        }
        results
    }

    #[allow(clippy::too_many_lines)]
    async fn execute_one_tool(
        &self,
        turn_id: &str,
        mut call: ParsedToolCall,
        ctx: &ToolContext,
        events_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> ContentBlock {
        // Run `before_tool_call` hooks (allows host/plugin validation, policy gating, or argument repair).
        match self
            .hooks
            .run_before_tool_call(turn_id, &call.name, call.input, &ctx.turn_mode)
            .await
        {
            Ok(updated_input) => call.input = updated_input,
            Err(reason) => {
                let _ = events_tx.send(AgentEvent::ToolFinished {
                    turn_id: turn_id.to_string(),
                    tool_use_id: call.id.clone(),
                    name: call.name,
                    is_error: true,
                    duration_ms: 0,
                    diff: None,
                    overflow_path: None,
                    images: Vec::new(),
                });
                return ContentBlock::ToolResult {
                    tool_use_id: call.id,
                    content: vec![ToolResultContent::Text {
                        text: format!("Tool call blocked by hook: {reason}"),
                    }],
                    is_error: true,
                };
            }
        }

        let summary = summarize_tool_call(&call.name, &call.input);
        let read_only = self
            .tools
            .get(&call.name)
            .is_some_and(|t| t.spec().read_only);

        let rule_verdict = evaluate_tool_call(&call.name, &call.input, &self.permission_rules);
        let high_risk = is_high_risk_tool_call(&call.name, &call.input);

        if self.approvals.is_explicitly_denied(&call.name)
            || rule_verdict == Some(RuleVerdict::Deny)
        {
            let reason = format!(
                "Tool '{}' is blocked by your permission/MCP policy.",
                call.name
            );
            let _ = events_tx.send(AgentEvent::ToolFinished {
                turn_id: turn_id.to_string(),
                tool_use_id: call.id.clone(),
                name: call.name,
                is_error: true,
                duration_ms: 0,
                diff: None,
                overflow_path: None,
                images: Vec::new(),
            });
            return ContentBlock::ToolResult {
                tool_use_id: call.id,
                content: vec![ToolResultContent::Text { text: reason }],
                is_error: true,
            };
        }

        let requires_approval =
            if high_risk && self.opts.approval_policy != ApprovalPolicy::FullAuto {
                true
            } else {
                match rule_verdict {
                    Some(RuleVerdict::Allow) => false,
                    Some(RuleVerdict::Ask | RuleVerdict::Deny) => true,
                    None => self.approvals.needs_approval(&call.name, read_only),
                }
            };

        if requires_approval {
            let req = ApprovalEngine::build_request(&call.name, &call.input, ctx);
            let title = match &req {
                perturn_protocol::UiRequest::Approval { title, .. } => title.clone(),
                _ => format!("Allow {}", call.name),
            };
            let _ = events_tx.send(AgentEvent::AttentionChanged {
                state: AttentionState::NeedsYou { title },
            });
            let _ = events_tx.send(AgentEvent::UiRequest {
                request: req.clone(),
            });

            let response = match &ctx.ui_handler {
                Some(handler) => handler.prompt(req).await,
                None => None,
            };
            let _ = events_tx.send(AgentEvent::AttentionChanged {
                state: AttentionState::Working,
            });

            if let ApprovalOutcome::Denied { reason } =
                self.approvals.apply_response(&call.name, response)
            {
                let _ = events_tx.send(AgentEvent::ToolFinished {
                    turn_id: turn_id.to_string(),
                    tool_use_id: call.id.clone(),
                    name: call.name.clone(),
                    is_error: true,
                    duration_ms: 0,
                    diff: None,
                    overflow_path: None,
                    images: Vec::new(),
                });
                return ContentBlock::ToolResult {
                    tool_use_id: call.id,
                    content: vec![ToolResultContent::Text { text: reason }],
                    is_error: true,
                };
            }
        }

        let _ = events_tx.send(AgentEvent::ToolStarted {
            turn_id: turn_id.to_string(),
            tool_use_id: call.id.clone(),
            name: call.name.clone(),
            summary: summary.clone(),
        });

        // Snapshot workspace file state before `edit`/`write`/`apply_patch` so `/rewind` can undo cleanly.
        if matches!(call.name.as_str(), "write" | "edit")
            && let Some(path_str) = call.input.get("path").and_then(Value::as_str)
        {
            let _ = self.checkpoints.record_before_edit(
                self.history.len(),
                &summary,
                self.history.len(),
                &self.opts.workspace,
                &[PathBuf::from(path_str)],
            );
        } else if call.name == "apply_patch"
            && let Some(patch_text) = call.input.get("patch").and_then(Value::as_str)
        {
            let targets: Vec<PathBuf> = perturn_tools::patch::extract_patch_paths(patch_text)
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect();
            if !targets.is_empty() {
                let _ = self.checkpoints.record_before_edit(
                    self.history.len(),
                    &summary,
                    self.history.len(),
                    &self.opts.workspace,
                    &targets,
                );
            }
        }

        let mut tool_span = self
            .tracer
            .start_tool_span(turn_id, None, &call.name, &call.id);
        let started = Instant::now();
        let image_label = call
            .input
            .get("caption")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| call.input.get("path").and_then(Value::as_str))
            .unwrap_or(&call.name)
            .to_string();
        let mut output = match self.tools.execute(&call.name, call.input, ctx).await {
            Ok(out) => out,
            Err(err) => ToolOutput::error(err.to_string()),
        };
        self.hooks
            .run_after_tool_result(turn_id, &call.name, &mut output)
            .await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(ref mut span) = tool_span
            && output.is_error
        {
            span.mark_error(None);
        }
        if tool_span.is_some() {
            self.tracer.finish_span(tool_span);
            self.tracer.flush_background();
        }

        let (redacted_content, redaction_hits) = if self.redactor.is_enabled() {
            self.redactor.redact_tool_output(&output.content)
        } else {
            (output.content, Vec::new())
        };
        if !redaction_hits.is_empty() {
            let mut rules: Vec<&str> = redaction_hits.iter().map(|h| h.rule.as_str()).collect();
            rules.sort_unstable();
            rules.dedup();
            let _ = events_tx.send(AgentEvent::UiRequest {
                request: UiRequest::Notify {
                    level: NotifyLevel::Warning,
                    message: format!(
                        "Redacted {} secret(s) ({}) from `{}` output before sending to LLM",
                        redaction_hits.len(),
                        rules.join(", "),
                        call.name
                    ),
                },
            });
        }

        let images: Vec<ToolImageAttachment> = redacted_content
            .iter()
            .filter_map(|item| match item {
                ToolResultContent::Image {
                    media_type,
                    data_base64,
                } => Some(ToolImageAttachment {
                    label: image_label.clone(),
                    media_type: media_type.clone(),
                    data_base64: data_base64.clone(),
                }),
                ToolResultContent::Text { .. } => None,
            })
            .collect();

        let _ = events_tx.send(AgentEvent::ToolFinished {
            turn_id: turn_id.to_string(),
            tool_use_id: call.id.clone(),
            name: call.name,
            is_error: output.is_error,
            duration_ms,
            diff: output.diff,
            overflow_path: output.overflow_path,
            images,
        });

        ContentBlock::ToolResult {
            tool_use_id: call.id,
            content: redacted_content,
            is_error: output.is_error,
        }
    }
}

enum CompactOutcome {
    Compacted(usize, usize),
    TooShort,
    Blocked,
}

fn workspaces_match(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a.to_string_lossy() == b.to_string_lossy(),
    }
}

struct PendingToolCall {
    id: String,
    name: String,
    args_json: String,
}

struct ParsedToolCall {
    id: String,
    name: String,
    input: Value,
}

struct StepOutput {
    assistant_text: String,
    blocks: Vec<ContentBlock>,
    tool_calls: Vec<ParsedToolCall>,
    usage: TokenUsage,
}

fn accumulate_usage(total: &mut TokenUsage, step: &TokenUsage) {
    total.input_tokens += step.input_tokens;
    total.output_tokens += step.output_tokens;
    total.cache_read_tokens += step.cache_read_tokens;
    total.cache_write_tokens += step.cache_write_tokens;
    if let Some(cost) = step.cost_usd {
        total.cost_usd = Some(total.cost_usd.unwrap_or(0.0) + cost);
    }
}

/// Queries `llm` for available model IDs (`GET /v1/models` and, on Perturn, `/v1/router/catalog`)
/// and merges them with provider defaults (always preserving `"auto"` first for Perturn).
pub async fn discover_models(
    provider: &str,
    active_model: &str,
    llm: &dyn LlmProvider,
) -> Vec<String> {
    let mut out = Vec::new();
    if provider.eq_ignore_ascii_case("perturn") {
        out.push("auto".to_string());
    }
    if !active_model.is_empty() && !out.iter().any(|m| m == active_model) {
        out.push(active_model.to_string());
    }
    let remote = llm.list_models().await;
    for id in remote {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    for fallback in default_models_for_provider(provider) {
        let s = (*fallback).to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn default_models_for_provider(provider: &str) -> &'static [&'static str] {
    match provider.to_ascii_lowercase().as_str() {
        "perturn" => &[
            "auto",
            "anthropic/claude-sonnet-4",
            "anthropic/claude-opus-4",
            "openai/gpt-5",
            "openai/gpt-4.1",
            "google/gemini-2.5-pro",
            "google/gemini-2.5-flash",
            "deepseek/deepseek-r1",
        ],
        "anthropic" => &[
            "claude-sonnet-4-20250514",
            "claude-opus-4-20250514",
            "claude-3-7-sonnet-latest",
            "claude-3-5-haiku-latest",
        ],
        "openai" | "openai-chat" => &["gpt-5", "gpt-4.1", "gpt-4.1-mini", "o3", "o4-mini"],
        "gemini" => &["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash"],
        "ollama" => &["qwen2.5-coder:32b", "deepseek-r1:32b", "llama3.3:70b"],
        _ => &[
            "anthropic/claude-sonnet-4",
            "anthropic/claude-opus-4",
            "openai/gpt-5",
            "google/gemini-2.5-pro",
            "deepseek/deepseek-r1",
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_llm::{AuthScheme, HttpLlmClient, ProviderEndpoint, ProviderPolicy};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// Multi-step mock OpenAI-compatible SSE server:
    /// Turn 1: calls `read` on `greeting.txt`
    /// Turn 2: calls `edit` to replace `world` -> `Perturn`
    /// Turn 3: returns final summary text
    async fn start_scripted_llm() -> String {
        let step = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llm");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let step = Arc::clone(&step);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32_768];
                    let read_n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_head = String::from_utf8_lossy(&buf[..read_n]);
                    if req_head.starts_with("GET ") {
                        let json_body = r#"{"entries":[{"servedSlug":"anthropic/claude-sonnet-4","tier":"high","reportedUsd":0.0042,"wasted":false}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                            json_body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let n = step.fetch_add(1, Ordering::SeqCst);
                    let sse = match n {
                        0 => concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"greeting.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: [DONE]\n\n"
                        ),
                        1 => concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"edit\",\"arguments\":\"{\\\"path\\\":\\\"greeting.txt\\\",\\\"old_string\\\":\\\"world\\\",\\\"new_string\\\":\\\"Perturn\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: [DONE]\n\n"
                        ),
                        _ => concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"Updated greeting.txt to greet Perturn.\"},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":10}}\n\n",
                            "data: [DONE]\n\n"
                        ),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn end_to_end_multi_step_read_edit_and_persist() {
        let dir = tempdir().expect("workspace");
        std::fs::write(dir.path().join("greeting.txt"), "hello world\n").expect("seed");
        let base_url = start_scripted_llm().await;

        let http = reqwest::Client::builder().no_proxy().build().expect("http");
        let llm: Arc<dyn LlmProvider> = Arc::new(HttpLlmClient::new(
            http,
            ProviderEndpoint {
                base_url,
                auth: AuthScheme::Bearer(format!("{}_{}", "amrt", "mock")),
            },
            ProviderPolicy::AllowList(vec!["perturn".to_string()]),
        ));
        let tools = Arc::new(ToolRegistry::with_builtins());
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));

        let mut session = AgentSession::open(
            SessionOptions {
                workspace: dir.path().to_path_buf(),
                home_dir: None,
                provider: "perturn".to_string(),
                wire: WireProtocol::OpenAiChat,
                model: "auto".to_string(),
                approval_policy: ApprovalPolicy::FullAuto,
                max_steps_per_turn: 10,
                headless: true,
                system_prompt_extra: None,
                ui_handler: None,
                session_id: None,
                enable_subagents: false,
                auto_compact_threshold_pct: 85,
                subagent_meta: None,
            },
            llm,
            tools,
            Arc::clone(&store),
        )
        .expect("open session");

        let (tx, mut rx) = mpsc::unbounded_channel();
        let reply = session
            .run_turn(
                "Update greeting.txt to say Perturn",
                TurnMode::Agent,
                CancellationToken::new(),
                &tx,
            )
            .await
            .expect("run turn");

        assert!(reply.contains("Updated greeting.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("greeting.txt")).expect("read file"),
            "hello Perturn\n"
        );

        let mut saw_diff = false;
        let mut saw_settled = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::ToolFinished { diff: Some(d), .. } if d.path == "greeting.txt" => {
                    saw_diff = true;
                }
                AgentEvent::TurnSettled { .. } => saw_settled = true,
                _ => {}
            }
        }
        assert!(saw_diff, "expected structured FileDiff event");
        assert!(saw_settled, "expected TurnSettled event");

        // Verify SQLite persisted all 6 messages (user, asst read, tool read, asst edit, tool edit, asst final).
        let entries = store
            .list_entries(session.session_id(), None, None)
            .expect("entries");
        assert_eq!(entries.len(), 6);
    }

    #[test]
    fn chat_mode_and_restrict_tools_strip_coding_tools_and_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let llm: Arc<dyn LlmProvider> = Arc::new(HttpLlmClient::new(
            reqwest::Client::new(),
            ProviderEndpoint {
                base_url: "http://127.0.0.1:1".to_string(),
                auth: AuthScheme::Bearer("test".to_string()),
            },
            ProviderPolicy::AllowList(vec!["perturn".to_string()]),
        ));
        let tools = Arc::new(ToolRegistry::with_builtins());
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let mut session = AgentSession::open(
            SessionOptions {
                workspace: dir.path().join("chat"),
                home_dir: None,
                provider: "perturn".to_string(),
                wire: WireProtocol::OpenAiChat,
                model: "auto".to_string(),
                approval_policy: ApprovalPolicy::AutoRead,
                max_steps_per_turn: 10,
                headless: false,
                system_prompt_extra: None,
                ui_handler: None,
                session_id: None,
                enable_subagents: true,
                auto_compact_threshold_pct: 85,
                subagent_meta: None,
            },
            llm,
            tools,
            store,
        )
        .expect("open session");

        session.set_chat_mode(true);
        session.restrict_tools(&["web_search".to_string(), "web_fetch".to_string()]);

        let req = session.build_llm_request(&TurnMode::Agent);
        let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["web_fetch", "web_search"]);
        assert!(req.system_prompt.contains("This is a Chat, not a project"));
        assert!(
            !req.system_prompt
                .contains("Always inspect files with `read`")
        );
        assert!(!req.extra_headers.contains_key("X-Agentdox-Scope"));
        assert!(!req.extra_headers.contains_key("X-Agentdox-Origin"));
    }

    #[tokio::test]
    async fn cancel_aborts_pending_llm_stream_handshake() {
        struct HangingLlm;

        #[async_trait::async_trait]
        impl LlmProvider for HangingLlm {
            async fn stream(
                &self,
                _req: &LlmRequest,
            ) -> Result<
                mpsc::Receiver<Result<StreamEvent, perturn_llm::LlmError>>,
                perturn_llm::LlmError,
            > {
                std::future::pending().await
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let llm: Arc<dyn LlmProvider> = Arc::new(HangingLlm);
        let tools = Arc::new(ToolRegistry::with_builtins());
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let mut session = AgentSession::open(
            SessionOptions {
                workspace: dir.path().to_path_buf(),
                home_dir: None,
                provider: "perturn".to_string(),
                wire: WireProtocol::OpenAiChat,
                model: "auto".to_string(),
                approval_policy: ApprovalPolicy::FullAuto,
                max_steps_per_turn: 4,
                headless: true,
                system_prompt_extra: None,
                ui_handler: None,
                session_id: None,
                enable_subagents: false,
                auto_compact_threshold_pct: 85,
                subagent_meta: None,
            },
            llm,
            tools,
            store,
        )
        .expect("open session");

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            cancel_trigger.cancel();
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            session.run_turn("hello", TurnMode::Agent, cancel, &tx),
        )
        .await
        .expect("cancellation must not hang on llm.stream()")
        .expect("aborted turn settles cleanly");
        assert_eq!(result, "");

        let mut saw_aborted = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, AgentEvent::TurnSettled { aborted: true, .. }) {
                saw_aborted = true;
            }
        }
        assert!(saw_aborted, "expected TurnSettled {{ aborted: true }}");
    }
}
