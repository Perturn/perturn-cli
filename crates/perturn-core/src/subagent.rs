//! Lightweight in-process Tokio subagent runtime (`task` and parallel `tasks` tools).
//!
//! Each subagent shares the parent's `Arc<dyn LlmProvider>` and `Arc<SqliteSessionStore>`
//! inside the same Rust process (~2 MB RAM, instant spawn, isolated tool allowlist,
//! Perturn `X-Omp-Subagent*` router headers, and resumable `subagent:<uuid>` handles).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::join_all;
use perturn_auth::ApprovalPolicy;
use perturn_llm::LlmProvider;
use perturn_protocol::{AgentEvent, SubagentStatus, TurnMode, WireProtocol};
use perturn_session::SqliteSessionStore;
use perturn_tools::{
    SandboxMode, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec,
};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::{AgentSession, SessionOptions};
use crate::approval::ApprovalOverrideResolver;
use crate::headers::SubagentHeaderMeta;
use crate::hooks::HookRegistry;
use crate::permissions::PermissionRulesConfig;
use crate::redact::SecretRedactor;

/// Default maximum concurrent subagents in a `tasks` fan-out batch.
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: usize = 4;
const DEFAULT_SUBAGENT_MAX_STEPS: usize = 16;
const MAX_SUBAGENT_STEPS: usize = 32;
const DEFAULT_SUBAGENT_TIMEOUT: Duration = Duration::from_secs(180);

/// Shared runtime handle owned by a top-level [`AgentSession`] and wired into `task` / `tasks`.
pub struct SubagentRuntime {
    parent_session_id: Mutex<Uuid>,
    workspace: PathBuf,
    home_dir: Option<PathBuf>,
    provider: String,
    wire: WireProtocol,
    model: Mutex<String>,
    llm: Arc<dyn LlmProvider>,
    base_tools: Arc<ToolRegistry>,
    store: Arc<SqliteSessionStore>,
    max_concurrent: usize,
    events_tx: Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>,
    hooks: Option<HookRegistry>,
    sandbox_mode: Mutex<SandboxMode>,
    permission_rules: Mutex<PermissionRulesConfig>,
    redactor: Mutex<Option<SecretRedactor>>,
    approval_policy: Mutex<ApprovalPolicy>,
    approval_override: Mutex<Option<ApprovalOverrideResolver>>,
}

/// Parameters for launching or resuming one subagent task.
#[derive(Debug, Clone)]
pub struct SubagentSpec {
    pub prompt: String,
    pub label: String,
    pub read_only: bool,
    pub effort: String,
    pub allowed_tools: Option<Vec<String>>,
    pub resume: Option<String>,
    pub max_steps: usize,
}

/// Outcome of one completed subagent execution.
#[derive(Debug, Clone)]
pub struct SubagentResult {
    pub subagent_id: Uuid,
    pub label: String,
    pub reply: String,
    pub is_error: bool,
}

impl SubagentRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        parent_session_id: Uuid,
        workspace: PathBuf,
        home_dir: Option<PathBuf>,
        provider: String,
        wire: WireProtocol,
        model: String,
        llm: Arc<dyn LlmProvider>,
        base_tools: Arc<ToolRegistry>,
        store: Arc<SqliteSessionStore>,
    ) -> Self {
        Self {
            parent_session_id: Mutex::new(parent_session_id),
            workspace,
            home_dir,
            provider,
            wire,
            model: Mutex::new(model),
            llm,
            base_tools,
            store,
            max_concurrent: DEFAULT_MAX_CONCURRENT_SUBAGENTS,
            events_tx: Mutex::new(None),
            hooks: None,
            sandbox_mode: Mutex::new(SandboxMode::Off),
            permission_rules: Mutex::new(PermissionRulesConfig::default()),
            redactor: Mutex::new(None),
            approval_policy: Mutex::new(ApprovalPolicy::AutoRead),
            approval_override: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = Some(hooks);
        self
    }

    #[must_use]
    pub fn with_approval_policy(self, policy: ApprovalPolicy) -> Self {
        self.set_approval_policy(policy);
        self
    }

    pub fn set_approval_policy(&self, policy: ApprovalPolicy) {
        if let Ok(mut guard) = self.approval_policy.lock() {
            *guard = policy;
        }
    }

    pub fn set_sandbox_mode(&self, mode: SandboxMode) {
        if let Ok(mut guard) = self.sandbox_mode.lock() {
            *guard = mode;
        }
    }

    pub fn set_permission_rules(&self, rules: PermissionRulesConfig) {
        if let Ok(mut guard) = self.permission_rules.lock() {
            *guard = rules;
        }
    }

    pub fn set_redactor(&self, redactor: Option<SecretRedactor>) {
        if let Ok(mut guard) = self.redactor.lock() {
            *guard = redactor;
        }
    }

    pub fn set_approval_override(&self, resolver: Option<ApprovalOverrideResolver>) {
        if let Ok(mut guard) = self.approval_override.lock() {
            *guard = resolver;
        }
    }

    pub fn set_parent_session_id(&self, id: Uuid) {
        if let Ok(mut guard) = self.parent_session_id.lock() {
            *guard = id;
        }
    }

    pub fn set_model(&self, model: String) {
        if let Ok(mut guard) = self.model.lock() {
            *guard = model;
        }
    }

    pub fn set_events_sink(&self, tx: Option<mpsc::UnboundedSender<AgentEvent>>) {
        if let Ok(mut guard) = self.events_tx.lock() {
            *guard = tx;
        }
    }

    fn emit_progress(&self, subagent_id: &str, label: &str, status: SubagentStatus, detail: &str) {
        if let Ok(guard) = self.events_tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(AgentEvent::SubagentProgress {
                subagent_id: subagent_id.to_string(),
                label: label.to_string(),
                status,
                detail: detail.to_string(),
            });
        }
    }

    /// Executes a single in-process Tokio subagent task and persists its transcript in SQLite.
    #[allow(clippy::too_many_lines)]
    pub async fn run_one(
        self: &Arc<Self>,
        spec: SubagentSpec,
        parent_cancel: CancellationToken,
    ) -> SubagentResult {
        let parent_id = self
            .parent_session_id
            .lock()
            .map_or_else(|_| Uuid::nil(), |g| *g);
        let model = self
            .model
            .lock()
            .map_or_else(|_| "auto".to_string(), |g| g.clone());
        let workspace_str = self.workspace.to_string_lossy().into_owned();

        // Resolve or create the persisted child session row.
        let session_id = if let Some(ref handle) = spec.resume {
            match parse_subagent_handle(handle) {
                Ok(id) => match self.store.get_session(id) {
                    Ok(Some(existing))
                        if existing.is_subagent
                            && subagent_workspaces_match(
                                &self.workspace,
                                Path::new(&existing.workspace_path),
                            ) =>
                    {
                        id
                    }
                    Ok(Some(existing)) if !existing.is_subagent => {
                        return SubagentResult {
                            subagent_id: id,
                            label: spec.label,
                            reply: format!(
                                "cannot resume {handle}: session is not a subagent session"
                            ),
                            is_error: true,
                        };
                    }
                    Ok(Some(_)) => {
                        return SubagentResult {
                            subagent_id: id,
                            label: spec.label,
                            reply: format!(
                                "cannot resume {handle}: belongs to a different workspace"
                            ),
                            is_error: true,
                        };
                    }
                    Ok(None) => {
                        return SubagentResult {
                            subagent_id: id,
                            label: spec.label,
                            reply: format!("cannot resume {handle}: subagent session not found"),
                            is_error: true,
                        };
                    }
                    Err(e) => {
                        return SubagentResult {
                            subagent_id: id,
                            label: spec.label,
                            reply: format!("failed to look up subagent session: {e}"),
                            is_error: true,
                        };
                    }
                },
                Err(msg) => {
                    return SubagentResult {
                        subagent_id: Uuid::nil(),
                        label: spec.label,
                        reply: msg,
                        is_error: true,
                    };
                }
            }
        } else {
            let title = format!("[subagent] {}", spec.label);
            match self.store.create_session(
                &workspace_str,
                &title,
                &format!("{}/{model}", self.provider),
                Some(parent_id),
            ) {
                Ok(s) => s.id,
                Err(e) => {
                    return SubagentResult {
                        subagent_id: Uuid::nil(),
                        label: spec.label,
                        reply: format!("failed to create subagent session: {e}"),
                        is_error: true,
                    };
                }
            }
        };

        let handle_str = format!("subagent:{session_id}");
        self.emit_progress(
            &handle_str,
            &spec.label,
            SubagentStatus::Starting,
            "spawning in-process subagent",
        );

        // Build an isolated child tool registry (never includes `task`, `tasks`, or `ask_user`).
        let child_tools = self.build_child_tools(spec.allowed_tools.as_deref(), spec.read_only);
        let child_mode = if spec.read_only {
            TurnMode::Ask
        } else {
            TurnMode::Agent
        };

        let parent_policy = self
            .approval_policy
            .lock()
            .map_or(ApprovalPolicy::AutoRead, |g| *g);

        let mut child_session = match AgentSession::open(
            SessionOptions {
                workspace: self.workspace.clone(),
                home_dir: self.home_dir.clone(),
                provider: self.provider.clone(),
                wire: self.wire,
                model,
                approval_policy: parent_policy,
                max_steps_per_turn: spec.max_steps.clamp(1, MAX_SUBAGENT_STEPS),
                headless: true,
                system_prompt_extra: Some(format!(
                    "You are a focused subagent ({}) delegated by a parent agent. \
                     Be concise, thorough, and return exact file paths, line numbers, and findings.",
                    spec.label
                )),
                ui_handler: None,
                session_id: Some(session_id),
                enable_subagents: false,
                auto_compact_threshold_pct: 90,
                subagent_meta: Some(SubagentHeaderMeta {
                    parent_session_id: parent_id.to_string(),
                    effort: spec.effort.clone(),
                }),
            },
            Arc::clone(&self.llm),
            Arc::new(child_tools),
            Arc::clone(&self.store),
        ) {
            Ok(s) => s,
            Err(e) => {
                let reply = format!("failed to start subagent: {e}");
                self.emit_progress(
                    &handle_str,
                    &spec.label,
                    SubagentStatus::Error,
                    &e.to_string(),
                );
                if let Some(hooks) = &self.hooks {
                    let summary: String = reply.chars().take(240).collect();
                    hooks
                        .run_subagent_stop(&handle_str, &spec.label, false, &summary)
                        .await;
                }
                return SubagentResult {
                    subagent_id: session_id,
                    label: spec.label,
                    reply,
                    is_error: true,
                };
            }
        };

        let sandbox_mode = self.sandbox_mode.lock().map_or(SandboxMode::Off, |g| *g);
        child_session.set_sandbox_mode(sandbox_mode);
        if let Ok(guard) = self.permission_rules.lock() {
            child_session.set_permission_rules(guard.clone());
        }
        if let Ok(guard) = self.redactor.lock()
            && let Some(ref redactor) = *guard
        {
            child_session.set_redactor(redactor.clone());
        }
        if let Ok(guard) = self.approval_override.lock()
            && let Some(ref resolver) = *guard
        {
            child_session.set_approval_override(Arc::clone(resolver));
        }
        if let Some(ref hooks) = self.hooks {
            child_session.attach_hooks(hooks.clone());
        }

        let (child_tx, mut child_rx) = mpsc::unbounded_channel();
        let rt_clone = Arc::clone(self);
        let label_clone = spec.label.clone();
        let handle_clone = handle_str.clone();
        let forwarder = tokio::spawn(async move {
            let mut saw_aborted = false;
            while let Some(ev) = child_rx.recv().await {
                match ev {
                    AgentEvent::ToolStarted { summary, .. } => {
                        rt_clone.emit_progress(
                            &handle_clone,
                            &label_clone,
                            SubagentStatus::Running,
                            &summary,
                        );
                    }
                    AgentEvent::TurnSettled { aborted: true, .. } => {
                        saw_aborted = true;
                    }
                    _ => {}
                }
            }
            saw_aborted
        });

        let child_cancel = parent_cancel.child_token();
        let run_fut =
            child_session.run_turn(&spec.prompt, child_mode, child_cancel.clone(), &child_tx);
        let outcome = tokio::time::timeout(DEFAULT_SUBAGENT_TIMEOUT, run_fut).await;
        if outcome.is_err() {
            child_cancel.cancel();
        }
        drop(child_tx);
        let saw_aborted = forwarder.await.unwrap_or(false);

        let result = match outcome {
            Ok(Ok(_)) if saw_aborted || child_cancel.is_cancelled() => {
                self.emit_progress(&handle_str, &spec.label, SubagentStatus::Aborted, "aborted");
                SubagentResult {
                    subagent_id: session_id,
                    label: spec.label,
                    reply: "subagent aborted".to_string(),
                    is_error: true,
                }
            }
            Ok(Ok(reply)) => {
                let detail = if reply.is_empty() {
                    "completed".to_string()
                } else {
                    reply
                        .lines()
                        .next()
                        .unwrap_or("completed")
                        .chars()
                        .take(80)
                        .collect()
                };
                self.emit_progress(&handle_str, &spec.label, SubagentStatus::Done, &detail);
                SubagentResult {
                    subagent_id: session_id,
                    label: spec.label,
                    reply,
                    is_error: false,
                }
            }
            Ok(Err(crate::CoreError::Aborted)) => {
                self.emit_progress(&handle_str, &spec.label, SubagentStatus::Aborted, "aborted");
                SubagentResult {
                    subagent_id: session_id,
                    label: spec.label,
                    reply: "subagent aborted".to_string(),
                    is_error: true,
                }
            }
            Ok(Err(e)) => {
                self.emit_progress(
                    &handle_str,
                    &spec.label,
                    SubagentStatus::Error,
                    &e.to_string(),
                );
                SubagentResult {
                    subagent_id: session_id,
                    label: spec.label,
                    reply: format!("subagent error: {e}"),
                    is_error: true,
                }
            }
            Err(_) => {
                self.emit_progress(&handle_str, &spec.label, SubagentStatus::Error, "timed out");
                SubagentResult {
                    subagent_id: session_id,
                    label: spec.label,
                    reply: format!(
                        "subagent timed out after {}s",
                        DEFAULT_SUBAGENT_TIMEOUT.as_secs()
                    ),
                    is_error: true,
                }
            }
        };
        if let Some(hooks) = &self.hooks {
            let summary: String = result.reply.chars().take(240).collect();
            hooks
                .run_subagent_stop(&handle_str, &result.label, !result.is_error, &summary)
                .await;
        }
        result
    }

    fn build_child_tools(
        &self,
        explicit_allowlist: Option<&[String]>,
        read_only: bool,
    ) -> ToolRegistry {
        let disallowed = ["task", "tasks", "ask_user"];
        let filtered: Option<Vec<String>> = explicit_allowlist.map(|list| {
            list.iter()
                .filter(|name| !disallowed.contains(&name.as_str()))
                .cloned()
                .collect()
        });
        let reg = self
            .base_tools
            .filtered_clone(filtered.as_deref(), read_only);
        // Strip disallowed tools even when `explicit_allowlist` was None.
        let clean = ToolRegistry::new();
        for spec in reg.specs_for_mode(&TurnMode::Agent) {
            if !disallowed.contains(&spec.name.as_str())
                && let Some(t) = reg.get(&spec.name)
            {
                clean.register(t);
            }
        }
        clean
    }
}

/// Built-in `task` tool: spawns or resumes a single lightweight in-process Tokio subagent.
pub struct TaskTool {
    runtime: Arc<SubagentRuntime>,
}

impl TaskTool {
    pub fn new(runtime: Arc<SubagentRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task".to_string(),
            description: "Delegate a focused subtask to a lightweight in-process subagent with its own isolated context window. Returns the subagent's findings and a resumable `subagent:<uuid>` handle.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Clear instructions and expected output for the subagent" },
                    "label": { "type": "string", "description": "Short 2-5 word role/label for progress display" },
                    "read_only": { "type": "boolean", "description": "Restrict subagent to read-only tools (default: true)" },
                    "effort": { "type": "string", "enum": ["low", "medium", "high"], "description": "Effort tier hint (default: medium)" },
                    "tools": { "type": "array", "items": { "type": "string" }, "description": "Optional explicit tool allowlist" },
                    "resume": { "type": "string", "description": "Optional `subagent:<uuid>` handle to continue an earlier subagent" },
                    "max_steps": { "type": "integer", "description": "Maximum tool steps (default: 16, max: 32)" }
                },
                "required": ["prompt"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let mut spec = parse_subagent_spec(&input)?;
        if !matches!(ctx.turn_mode, TurnMode::Agent) {
            spec.read_only = true;
        }
        let res = self.runtime.run_one(spec, ctx.cancel.clone()).await;
        let text = format!(
            "[subagent:{} | {}]\n{}",
            res.subagent_id, res.label, res.reply
        );
        if res.is_error {
            Ok(ToolOutput::error(text))
        } else {
            Ok(ToolOutput::text(text))
        }
    }
}

/// Built-in `tasks` tool: runs multiple independent subagents concurrently with bounded parallelism.
pub struct TasksTool {
    runtime: Arc<SubagentRuntime>,
}

impl TasksTool {
    pub fn new(runtime: Arc<SubagentRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for TasksTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tasks".to_string(),
            description: "Run multiple independent in-process subagents in parallel (bounded concurrency) and return all results with their resumable `subagent:<uuid>` handles.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "prompt": { "type": "string" },
                                "label": { "type": "string" },
                                "read_only": { "type": "boolean" },
                                "effort": { "type": "string", "enum": ["low", "medium", "high"] },
                                "tools": { "type": "array", "items": { "type": "string" } },
                                "resume": { "type": "string" },
                                "max_steps": { "type": "integer" }
                            },
                            "required": ["prompt"]
                        },
                        "description": "List of independent subtasks to execute concurrently"
                    }
                },
                "required": ["tasks"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let arr = input
            .get("tasks")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::InvalidInput("missing array `tasks`".to_string()))?;
        if arr.is_empty() {
            return Err(ToolError::InvalidInput(
                "`tasks` must not be empty".to_string(),
            ));
        }

        let mut specs = Vec::with_capacity(arr.len());
        for item in arr {
            let mut spec = parse_subagent_spec(item)?;
            if !matches!(ctx.turn_mode, TurnMode::Agent) {
                spec.read_only = true;
            }
            specs.push(spec);
        }

        let sem = Arc::new(Semaphore::new(self.runtime.max_concurrent.max(1)));
        let futs = specs.into_iter().map(|spec| {
            let rt = Arc::clone(&self.runtime);
            let sem = Arc::clone(&sem);
            let cancel = ctx.cancel.clone();
            async move {
                let _permit = sem.acquire_owned().await;
                rt.run_one(spec, cancel).await
            }
        });

        let results = join_all(futs).await;
        let mut combined = String::new();
        let mut any_error = false;
        for (idx, res) in results.into_iter().enumerate() {
            if res.is_error {
                any_error = true;
            }
            if idx > 0 {
                combined.push_str("\n---\n");
            }
            let status = if res.is_error { "error" } else { "ok" };
            let _ = write!(
                combined,
                "[subagent:{} | {} | {status}]\n{}",
                res.subagent_id, res.label, res.reply
            );
        }

        if any_error {
            Ok(ToolOutput::error(combined))
        } else {
            Ok(ToolOutput::text(combined))
        }
    }
}

fn parse_subagent_spec(input: &Value) -> Result<SubagentSpec, ToolError> {
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolError::InvalidInput("subagent `prompt` must not be empty".to_string()))?
        .to_string();
    let label = input
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("subagent")
        .to_string();
    let read_only = input
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or("medium")
        .to_string();
    let allowed_tools = input.get("tools").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect()
    });
    let resume = input
        .get("resume")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let max_steps = input
        .get("max_steps")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_SUBAGENT_MAX_STEPS);

    Ok(SubagentSpec {
        prompt,
        label,
        read_only,
        effort,
        allowed_tools,
        resume,
        max_steps,
    })
}

fn subagent_workspaces_match(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a.to_string_lossy() == b.to_string_lossy(),
    }
}

fn parse_subagent_handle(raw: &str) -> Result<Uuid, String> {
    let trimmed = raw.trim();
    let uuid_str = trimmed.strip_prefix("subagent:").unwrap_or(trimmed);
    Uuid::parse_str(uuid_str)
        .map_err(|_| format!("invalid subagent resume handle '{raw}' (expected subagent:<uuid>)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_llm::{LlmError, LlmRequest, StreamEvent};
    use perturn_protocol::TokenUsage;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    struct MockSubagentLlm {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmProvider for MockSubagentLlm {
        async fn stream(
            &self,
            req: &LlmRequest,
        ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(8);
            let reply = if req.extra_headers.get("X-Omp-Subagent").map(String::as_str) == Some("1")
            {
                let msg_count = req.messages.len();
                format!("subagent-ok(call={n},msgs={msg_count})")
            } else {
                "parent-ok".to_string()
            };
            let _ = tx.send(Ok(StreamEvent::TextDelta(reply))).await;
            let _ = tx.send(Ok(StreamEvent::Usage(TokenUsage::default()))).await;
            let _ = tx
                .send(Ok(StreamEvent::Done {
                    stop_reason: "stop".to_string(),
                }))
                .await;
            Ok(rx)
        }
    }

    #[tokio::test]
    async fn parallel_subagents_persist_and_resume_in_process() {
        let dir = tempdir().expect("workspace");
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("db"));
        let parent = store
            .create_session(
                &dir.path().to_string_lossy(),
                "Parent",
                "perturn/auto",
                None,
            )
            .expect("parent session");
        let llm: Arc<dyn LlmProvider> = Arc::new(MockSubagentLlm {
            calls: AtomicUsize::new(0),
        });
        let base_tools = Arc::new(ToolRegistry::with_builtins());

        let rt = Arc::new(SubagentRuntime::new(
            parent.id,
            dir.path().to_path_buf(),
            None,
            "perturn".to_string(),
            WireProtocol::OpenAiChat,
            "auto".to_string(),
            llm,
            base_tools,
            Arc::clone(&store),
        ));

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        rt.set_events_sink(Some(ev_tx));

        let tasks_tool = TasksTool::new(Arc::clone(&rt));
        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);
        let batch_out = tasks_tool
            .execute(
                json!({
                    "tasks": [
                        { "label": "scanner-a", "prompt": "Check module A" },
                        { "label": "scanner-b", "prompt": "Check module B" }
                    ]
                }),
                &ctx,
            )
            .await
            .expect("parallel tasks");
        assert!(!batch_out.is_error);

        let subs = store.list_subagents(parent.id).expect("subagents");
        assert_eq!(subs.len(), 2);
        assert!(subs.iter().all(|s| s.is_subagent));

        // Resume the first subagent by `subagent:<uuid>` handle and verify history grew.
        let single_tool = TaskTool::new(Arc::clone(&rt));
        let resume_handle = format!("subagent:{}", subs[0].id);
        let resumed = single_tool
            .execute(
                json!({
                    "label": "scanner-a-followup",
                    "prompt": "Follow up on A",
                    "resume": resume_handle
                }),
                &ctx,
            )
            .await
            .expect("resume task");
        assert!(!resumed.is_error);
        let resumed_text = format!("{:?}", resumed.content);
        assert!(
            resumed_text.contains("msgs=3"),
            "resumed subagent should include prior 2 messages + new user message, got: {resumed_text}"
        );

        let mut progress_count = 0usize;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, AgentEvent::SubagentProgress { .. }) {
                progress_count += 1;
            }
        }
        assert!(
            progress_count >= 6,
            "expected Starting/Done progress events"
        );
    }
}
