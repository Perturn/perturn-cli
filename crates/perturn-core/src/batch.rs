//! Parallel Git worktree fan-out runtime ([`BatchRuntime`]) and built-in `batch` tool ([`BatchTool`]).
//!
//! Executes independent coding tasks concurrently inside isolated temporary git worktrees on
//! dedicated `perturn/wt-*` branches, captures changed files and unified diffs, optionally
//! merges non-conflicting changes back into the primary checkout sequentially, and preserves
//! any unmerged or conflicting worktree branches for safe manual inspection.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::join_all;
use perturn_auth::ApprovalPolicy;
use perturn_llm::LlmProvider;
use perturn_protocol::{AgentEvent, ReasoningEffort, SubagentStatus, TurnMode, WireProtocol};
use perturn_session::SqliteSessionStore;
use perturn_tools::{
    SandboxMode, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::{AgentSession, SessionOptions};
use crate::approval::ApprovalOverrideResolver;
use crate::headers::SubagentHeaderMeta;
use crate::hooks::HookRegistry;
use crate::permissions::PermissionRulesConfig;
use crate::redact::SecretRedactor;
use crate::worktree::{
    WorktreeHandle, create_isolated_worktree, diff_worktree_full, merge_worktree_into_main,
    remove_worktree, worktree_changed_files, worktree_diff_stat,
};

/// Default maximum number of worktree tasks executed concurrently.
pub const DEFAULT_BATCH_CONCURRENCY: usize = 4;
/// Upper bound on concurrent worktree workers per batch run.
pub const MAX_BATCH_CONCURRENCY: usize = 8;
/// Maximum number of tasks accepted in a single batch run.
pub const MAX_BATCH_TASKS: usize = 16;
/// Default maximum agent steps per worktree task.
pub const DEFAULT_BATCH_TASK_STEPS: usize = 20;
/// Upper bound on agent steps per worktree task.
pub const MAX_BATCH_TASK_STEPS: usize = 40;
const DEFAULT_BATCH_TASK_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REPORT_DIFF_BYTES: usize = 16 * 1024;

const fn default_batch_steps() -> usize {
    DEFAULT_BATCH_TASK_STEPS
}

/// Specification for one task executed inside an isolated git worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTaskSpec {
    pub label: String,
    pub prompt: String,
    #[serde(default = "default_batch_steps")]
    pub max_steps: usize,
}

/// File container (`*.json` or `*.toml`) describing a list of batch tasks for CLI or `/batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTasksFile {
    pub tasks: Vec<BatchTaskSpec>,
}

impl BatchTasksFile {
    /// Parses a [`BatchTasksFile`] from a JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|err| format!("invalid JSON batch tasks file: {err}"))
    }

    /// Parses a [`BatchTasksFile`] from a TOML string.
    pub fn from_toml_str(raw: &str) -> Result<Self, String> {
        toml::from_str(raw).map_err(|err| format!("invalid TOML batch tasks file: {err}"))
    }

    /// Loads a [`BatchTasksFile`] from disk, selecting JSON or TOML by file extension (with
    /// content-based fallback when the extension is unrecognized).
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read batch tasks file {}: {err}", path.display()))?;
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("json") => Self::from_json_str(&raw),
            Some("toml") => Self::from_toml_str(&raw),
            _ => Self::from_json_str(&raw).or_else(|json_err| {
                Self::from_toml_str(&raw).map_err(|toml_err| {
                    format!(
                        "failed to parse batch tasks file as JSON ({json_err}) or TOML ({toml_err})"
                    )
                })
            }),
        }
    }
}

/// Outcome of one isolated worktree task in a [`BatchRunReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchItemResult {
    pub label: String,
    pub branch: String,
    pub worktree_path: Option<PathBuf>,
    pub session_id: Uuid,
    pub reply: String,
    pub changed_files: Vec<String>,
    pub diff_stat: String,
    pub unified_diff: String,
    pub is_error: bool,
    pub merge_status: Option<String>,
    pub cleaned_up: bool,
}

/// Aggregated report across all tasks executed in a parallel worktree batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchRunReport {
    pub items: Vec<BatchItemResult>,
    pub succeeded: usize,
    pub failed: usize,
    pub merged: usize,
    pub cleaned_up: usize,
}

impl BatchRunReport {
    /// Renders a Markdown summary table followed by per-task branch, diff, and reply sections.
    pub fn format_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Batch Worktree Report\n");
        let _ = writeln!(
            out,
            "- **Tasks:** {} total | **Succeeded:** {} | **Failed:** {} | **Merged:** {} | **Cleaned up:** {}\n",
            self.items.len(),
            self.succeeded,
            self.failed,
            self.merged,
            self.cleaned_up
        );

        if self.items.is_empty() {
            out.push_str("_No tasks were executed._\n");
            return out;
        }

        out.push_str("| Task | Status | Branch | Files | Merge | Worktree |\n");
        out.push_str("| --- | --- | --- | ---: | --- | --- |\n");
        for item in &self.items {
            let status = if item.is_error { "error" } else { "ok" };
            let branch_cell = if item.branch.is_empty() {
                "-".to_string()
            } else {
                format!("`{}`", sanitize_table_cell(&item.branch))
            };
            let merge_cell = item
                .merge_status
                .as_deref()
                .map_or_else(|| "-".to_string(), sanitize_table_cell);
            let wt_cell = if item.cleaned_up {
                "cleaned up"
            } else if item.worktree_path.is_some() {
                "preserved"
            } else {
                "none"
            };
            let _ = writeln!(
                out,
                "| {} | {status} | {branch_cell} | {} | {merge_cell} | {wt_cell} |",
                sanitize_table_cell(&item.label),
                item.changed_files.len(),
            );
        }

        for item in &self.items {
            let status = if item.is_error { "error" } else { "ok" };
            let _ = writeln!(out, "\n### {} ({status})\n", item.label);
            if !item.branch.is_empty() {
                let _ = writeln!(out, "- **Branch:** `{}`", item.branch);
            }
            if !item.session_id.is_nil() {
                let _ = writeln!(out, "- **Session:** `{}`", item.session_id);
            }
            if item.cleaned_up {
                out.push_str("- **Worktree:** cleaned up\n");
            } else if let Some(ref wt_path) = item.worktree_path {
                let _ = writeln!(out, "- **Worktree (preserved):** `{}`", wt_path.display());
            }
            if let Some(ref merge_status) = item.merge_status {
                let _ = writeln!(out, "- **Merge:** {merge_status}");
            }
            if !item.changed_files.is_empty() {
                let files_joined = item
                    .changed_files
                    .iter()
                    .map(|f| format!("`{f}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "- **Changed files:** {files_joined}");
            }
            if !item.diff_stat.trim().is_empty() {
                let _ = writeln!(out, "\n```text\n{}\n```", item.diff_stat.trim_end());
            }
            if !item.unified_diff.trim().is_empty() {
                let _ = writeln!(out, "\n```diff\n{}\n```", item.unified_diff.trim_end());
            }
            if !item.reply.trim().is_empty() {
                let _ = writeln!(out, "\n{}", item.reply.trim());
            }
        }

        out
    }
}

/// Shared runtime handle coordinating parallel git worktree fan-out with full inheritance of
/// parent security policy (`sandbox_mode`, `permission_rules`, `redactor`, `approval_policy`,
/// `approval_override`, `hooks`, `fast_model`, and `reasoning_effort`).
pub struct BatchRuntime {
    parent_session_id: Mutex<Uuid>,
    workspace: PathBuf,
    home_dir: Option<PathBuf>,
    provider: String,
    wire: WireProtocol,
    model: Mutex<String>,
    llm: Arc<dyn LlmProvider>,
    base_tools: Arc<ToolRegistry>,
    store: Arc<SqliteSessionStore>,
    events_tx: Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>,
    hooks: Option<HookRegistry>,
    sandbox_mode: Mutex<SandboxMode>,
    permission_rules: Mutex<PermissionRulesConfig>,
    redactor: Mutex<Option<SecretRedactor>>,
    approval_policy: Mutex<ApprovalPolicy>,
    approval_override: Mutex<Option<ApprovalOverrideResolver>>,
    fast_model: Mutex<Option<String>>,
    reasoning_effort: Mutex<Option<ReasoningEffort>>,
    git_create_lock: AsyncMutex<()>,
}

impl BatchRuntime {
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
            events_tx: Mutex::new(None),
            hooks: None,
            sandbox_mode: Mutex::new(SandboxMode::Off),
            permission_rules: Mutex::new(PermissionRulesConfig::default()),
            redactor: Mutex::new(None),
            approval_policy: Mutex::new(ApprovalPolicy::AutoRead),
            approval_override: Mutex::new(None),
            fast_model: Mutex::new(None),
            reasoning_effort: Mutex::new(None),
            git_create_lock: AsyncMutex::new(()),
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

    pub fn set_approval_policy(&self, policy: ApprovalPolicy) {
        if let Ok(mut guard) = self.approval_policy.lock() {
            *guard = policy;
        }
    }

    pub fn set_approval_override(&self, resolver: Option<ApprovalOverrideResolver>) {
        if let Ok(mut guard) = self.approval_override.lock() {
            *guard = resolver;
        }
    }

    pub fn set_fast_model(&self, model: Option<String>) {
        if let Ok(mut guard) = self.fast_model.lock() {
            *guard = model;
        }
    }

    pub fn set_reasoning_effort(&self, effort: Option<ReasoningEffort>) {
        if let Ok(mut guard) = self.reasoning_effort.lock() {
            *guard = effort;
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

    fn build_child_tools(&self) -> ToolRegistry {
        const DISALLOWED: [&str; 4] = ["task", "tasks", "batch", "ask_user"];
        let reg = self.base_tools.filtered_clone(None, false);
        let clean = ToolRegistry::new();
        for spec in reg.specs_for_mode(&TurnMode::Agent) {
            if !DISALLOWED.contains(&spec.name.as_str())
                && let Some(tool) = reg.get(&spec.name)
            {
                clean.register(tool);
            }
        }
        clean
    }

    /// Runs `specs` concurrently across isolated git worktrees (bounded by `concurrency`), then
    /// sequentially merges (when `auto_merge` is true) and cleans up merged or unchanged worktrees.
    #[allow(clippy::too_many_lines)]
    pub async fn run_batch(
        self: &Arc<Self>,
        specs: Vec<BatchTaskSpec>,
        concurrency: usize,
        auto_merge: bool,
        cleanup_unchanged: bool,
        parent_cancel: CancellationToken,
    ) -> BatchRunReport {
        let capped_specs: Vec<BatchTaskSpec> = specs.into_iter().take(MAX_BATCH_TASKS).collect();
        if capped_specs.is_empty() {
            return BatchRunReport {
                items: Vec::new(),
                succeeded: 0,
                failed: 0,
                merged: 0,
                cleaned_up: 0,
            };
        }

        let effective_concurrency = concurrency.clamp(1, MAX_BATCH_CONCURRENCY);
        let sem = Arc::new(Semaphore::new(effective_concurrency));

        let futs = capped_specs.into_iter().map(|spec| {
            let rt = Arc::clone(self);
            let sem = Arc::clone(&sem);
            let cancel = parent_cancel.clone();
            async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    let label = normalized_label(&spec.label);
                    return (
                        BatchItemResult {
                            label,
                            branch: String::new(),
                            worktree_path: None,
                            session_id: Uuid::nil(),
                            reply: "batch worker semaphore closed".to_string(),
                            changed_files: Vec::new(),
                            diff_stat: String::new(),
                            unified_diff: String::new(),
                            is_error: true,
                            merge_status: None,
                            cleaned_up: false,
                        },
                        None,
                    );
                };
                rt.run_one_worktree(spec, cancel).await
            }
        });

        let raw_results = join_all(futs).await;

        let mut items = Vec::with_capacity(raw_results.len());
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut merged = 0usize;
        let mut cleaned_up = 0usize;

        for (mut item, maybe_wt) in raw_results {
            let has_changes =
                !item.changed_files.is_empty() || !item.unified_diff.trim().is_empty();

            if let Some(wt) = maybe_wt {
                if !item.is_error && has_changes {
                    if auto_merge {
                        let wt_for_merge = wt.clone();
                        let merge_res = tokio::task::spawn_blocking(move || {
                            merge_worktree_into_main(&wt_for_merge)
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("merge task join error: {e}")));

                        match merge_res {
                            Ok(msg) => {
                                item.merge_status = Some(msg);
                                merged += 1;
                                let wt_for_rm = wt.clone();
                                if tokio::task::spawn_blocking(move || remove_worktree(&wt_for_rm))
                                    .await
                                    .is_ok_and(|res| res.is_ok())
                                {
                                    item.cleaned_up = true;
                                }
                            }
                            Err(err) => {
                                item.merge_status = Some(format!(
                                    "merge failed (branch '{}' preserved): {err}",
                                    wt.branch
                                ));
                            }
                        }
                    }
                    // Unmerged items with changes are ALWAYS preserved for manual inspection.
                } else if !has_changes && cleanup_unchanged {
                    let wt_for_rm = wt.clone();
                    if tokio::task::spawn_blocking(move || remove_worktree(&wt_for_rm))
                        .await
                        .is_ok_and(|res| res.is_ok())
                    {
                        item.cleaned_up = true;
                    }
                }
            }

            if item.is_error {
                failed += 1;
            } else {
                succeeded += 1;
            }
            if item.cleaned_up {
                cleaned_up += 1;
            }
            items.push(item);
        }

        BatchRunReport {
            items,
            succeeded,
            failed,
            merged,
            cleaned_up,
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn run_one_worktree(
        self: &Arc<Self>,
        spec: BatchTaskSpec,
        parent_cancel: CancellationToken,
    ) -> (BatchItemResult, Option<WorktreeHandle>) {
        let label = normalized_label(&spec.label);
        let progress_label = format!("wt:{label}");

        if parent_cancel.is_cancelled() {
            let handle_str = format!("batch:{}", Uuid::new_v4());
            self.emit_progress(
                &handle_str,
                &progress_label,
                SubagentStatus::Aborted,
                "cancelled before worktree creation",
            );
            return (
                BatchItemResult {
                    label,
                    branch: String::new(),
                    worktree_path: None,
                    session_id: Uuid::nil(),
                    reply: "batch task aborted".to_string(),
                    changed_files: Vec::new(),
                    diff_stat: String::new(),
                    unified_diff: String::new(),
                    is_error: true,
                    merge_status: None,
                    cleaned_up: false,
                },
                None,
            );
        }

        let parent_id = self
            .parent_session_id
            .lock()
            .map_or_else(|_| Uuid::nil(), |g| *g);
        let model = self
            .model
            .lock()
            .map_or_else(|_| "auto".to_string(), |g| g.clone());
        let parent_policy = self
            .approval_policy
            .lock()
            .map_or(ApprovalPolicy::AutoRead, |g| *g);
        let sandbox_mode = self.sandbox_mode.lock().map_or(SandboxMode::Off, |g| *g);
        let permission_rules = self
            .permission_rules
            .lock()
            .map_or_else(|_| PermissionRulesConfig::default(), |g| g.clone());
        let redactor = self.redactor.lock().ok().and_then(|g| g.clone());
        let approval_override = self.approval_override.lock().ok().and_then(|g| g.clone());
        let fast_model = self.fast_model.lock().ok().and_then(|g| g.clone());
        let reasoning_effort = self.reasoning_effort.lock().ok().and_then(|g| *g);

        // Serialize only `git worktree add` to avoid `.git` ref/index lock races on concurrent start.
        let wt = {
            let _guard = self.git_create_lock.lock().await;
            let workspace = self.workspace.clone();
            let label_for_wt = label.clone();
            tokio::task::spawn_blocking(move || create_isolated_worktree(&workspace, &label_for_wt))
                .await
                .unwrap_or_else(|e| Err(format!("worktree create task join error: {e}")))
        };

        let wt = match wt {
            Ok(handle) => handle,
            Err(err) => {
                let handle_str = format!("batch:{}", Uuid::new_v4());
                let reply = format!("failed to create isolated worktree: {err}");
                self.emit_progress(&handle_str, &progress_label, SubagentStatus::Error, &err);
                if let Some(hooks) = &self.hooks {
                    let summary: String = reply.chars().take(240).collect();
                    hooks
                        .run_subagent_stop(&handle_str, &progress_label, false, &summary)
                        .await;
                }
                return (
                    BatchItemResult {
                        label,
                        branch: String::new(),
                        worktree_path: None,
                        session_id: Uuid::nil(),
                        reply,
                        changed_files: Vec::new(),
                        diff_stat: String::new(),
                        unified_diff: String::new(),
                        is_error: true,
                        merge_status: None,
                        cleaned_up: false,
                    },
                    None,
                );
            }
        };

        let wt_workspace_str = wt.path.to_string_lossy().into_owned();
        let title = format!("[batch] {label}");
        let session_id = match self.store.create_session(
            &wt_workspace_str,
            &title,
            &format!("{}/{model}", self.provider),
            Some(parent_id),
        ) {
            Ok(session) => session.id,
            Err(err) => {
                let handle_str = format!("batch:{}", Uuid::new_v4());
                let reply = format!("failed to create batch child session: {err}");
                self.emit_progress(
                    &handle_str,
                    &progress_label,
                    SubagentStatus::Error,
                    &err.to_string(),
                );
                if let Some(hooks) = &self.hooks {
                    let summary: String = reply.chars().take(240).collect();
                    hooks
                        .run_subagent_stop(&handle_str, &progress_label, false, &summary)
                        .await;
                }
                return (
                    BatchItemResult {
                        label,
                        branch: wt.branch.clone(),
                        worktree_path: Some(wt.path.clone()),
                        session_id: Uuid::nil(),
                        reply,
                        changed_files: Vec::new(),
                        diff_stat: String::new(),
                        unified_diff: String::new(),
                        is_error: true,
                        merge_status: None,
                        cleaned_up: false,
                    },
                    Some(wt),
                );
            }
        };

        let handle_str = format!("batch:{session_id}");
        self.emit_progress(
            &handle_str,
            &progress_label,
            SubagentStatus::Starting,
            &format!("starting worktree branch {}", wt.branch),
        );

        // Keep checkpoints/memory metadata outside the git worktree even when `home_dir` is `None`
        // so `.perturn/` files are never picked up as untracked worktree changes.
        let (child_home_dir, ephemeral_home_dir) = if let Some(ref home) = self.home_dir {
            (Some(home.clone()), None)
        } else {
            let temp_home = std::env::temp_dir()
                .join("perturn-batch-home")
                .join(session_id.to_string());
            (Some(temp_home.clone()), Some(temp_home))
        };

        let child_tools = self.build_child_tools();
        let max_steps = if spec.max_steps == 0 {
            DEFAULT_BATCH_TASK_STEPS
        } else {
            spec.max_steps.clamp(1, MAX_BATCH_TASK_STEPS)
        };

        let mut child_session = match AgentSession::open(
            SessionOptions {
                workspace: wt.path.clone(),
                home_dir: child_home_dir,
                provider: self.provider.clone(),
                wire: self.wire,
                model,
                approval_policy: parent_policy,
                max_steps_per_turn: max_steps,
                headless: true,
                system_prompt_extra: Some(format!(
                    "You are executing batch task '{label}' inside an isolated git worktree \
                     on branch '{}'. Make focused, clean edits within this workspace and \
                     concisely summarize all files modified or created.",
                    wt.branch
                )),
                ui_handler: None,
                session_id: Some(session_id),
                enable_subagents: false,
                auto_compact_threshold_pct: 90,
                subagent_meta: Some(SubagentHeaderMeta {
                    parent_session_id: parent_id.to_string(),
                    effort: "medium".to_string(),
                }),
            },
            Arc::clone(&self.llm),
            Arc::new(child_tools),
            Arc::clone(&self.store),
        ) {
            Ok(session) => session,
            Err(err) => {
                if let Some(ref dir) = ephemeral_home_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                let reply = format!("failed to open batch child session: {err}");
                self.emit_progress(
                    &handle_str,
                    &progress_label,
                    SubagentStatus::Error,
                    &err.to_string(),
                );
                if let Some(hooks) = &self.hooks {
                    let summary: String = reply.chars().take(240).collect();
                    hooks
                        .run_subagent_stop(&handle_str, &progress_label, false, &summary)
                        .await;
                }
                return (
                    BatchItemResult {
                        label,
                        branch: wt.branch.clone(),
                        worktree_path: Some(wt.path.clone()),
                        session_id,
                        reply,
                        changed_files: Vec::new(),
                        diff_stat: String::new(),
                        unified_diff: String::new(),
                        is_error: true,
                        merge_status: None,
                        cleaned_up: false,
                    },
                    Some(wt),
                );
            }
        };

        child_session.set_sandbox_mode(sandbox_mode);
        child_session.set_permission_rules(permission_rules);
        if let Some(redactor) = redactor {
            child_session.set_redactor(redactor);
        }
        if let Some(resolver) = approval_override {
            child_session.set_approval_override(resolver);
        }
        if let Some(ref hooks) = self.hooks {
            child_session.attach_hooks(hooks.clone());
        }
        child_session.set_fast_model(fast_model);
        child_session.set_reasoning_effort(reasoning_effort);

        let (child_tx, mut child_rx) = mpsc::unbounded_channel();
        let rt_clone = Arc::clone(self);
        let label_clone = progress_label.clone();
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
        let run_fut = child_session.run_turn(
            &spec.prompt,
            TurnMode::Agent,
            child_cancel.clone(),
            &child_tx,
        );
        let outcome = tokio::time::timeout(DEFAULT_BATCH_TASK_TIMEOUT, run_fut).await;
        if outcome.is_err() {
            child_cancel.cancel();
        }
        drop(child_tx);
        let saw_aborted = forwarder.await.unwrap_or(false);

        if let Some(ref dir) = ephemeral_home_dir {
            let _ = std::fs::remove_dir_all(dir);
        }

        let (reply, is_error) = match outcome {
            Ok(Ok(_)) if saw_aborted || child_cancel.is_cancelled() => {
                self.emit_progress(
                    &handle_str,
                    &progress_label,
                    SubagentStatus::Aborted,
                    "aborted",
                );
                ("batch task aborted".to_string(), true)
            }
            Ok(Ok(text)) => {
                let detail = if text.is_empty() {
                    "completed".to_string()
                } else {
                    text.lines()
                        .next()
                        .unwrap_or("completed")
                        .chars()
                        .take(80)
                        .collect()
                };
                self.emit_progress(&handle_str, &progress_label, SubagentStatus::Done, &detail);
                (text, false)
            }
            Ok(Err(crate::CoreError::Aborted)) => {
                self.emit_progress(
                    &handle_str,
                    &progress_label,
                    SubagentStatus::Aborted,
                    "aborted",
                );
                ("batch task aborted".to_string(), true)
            }
            Ok(Err(err)) => {
                self.emit_progress(
                    &handle_str,
                    &progress_label,
                    SubagentStatus::Error,
                    &err.to_string(),
                );
                (format!("batch task error: {err}"), true)
            }
            Err(_) => {
                self.emit_progress(
                    &handle_str,
                    &progress_label,
                    SubagentStatus::Error,
                    "timed out",
                );
                (
                    format!(
                        "batch task timed out after {}s",
                        DEFAULT_BATCH_TASK_TIMEOUT.as_secs()
                    ),
                    true,
                )
            }
        };

        if let Some(hooks) = &self.hooks {
            let summary: String = reply.chars().take(240).collect();
            hooks
                .run_subagent_stop(&handle_str, &progress_label, !is_error, &summary)
                .await;
        }

        let wt_for_git = wt.clone();
        let (changed_files, diff_stat, unified_diff) = tokio::task::spawn_blocking(move || {
            let changed = worktree_changed_files(&wt_for_git).unwrap_or_default();
            let stat = worktree_diff_stat(&wt_for_git).unwrap_or_default();
            let full_diff = diff_worktree_full(&wt_for_git).unwrap_or_default();
            let truncated = truncate_utf8_bytes(&full_diff, MAX_REPORT_DIFF_BYTES);
            (changed, stat, truncated)
        })
        .await
        .unwrap_or_else(|_| (Vec::new(), String::new(), String::new()));

        let item = BatchItemResult {
            label,
            branch: wt.branch.clone(),
            worktree_path: Some(wt.path.clone()),
            session_id,
            reply,
            changed_files,
            diff_stat,
            unified_diff,
            is_error,
            merge_status: None,
            cleaned_up: false,
        };
        (item, Some(wt))
    }
}

/// Built-in `batch` tool: fans out independent coding tasks concurrently across isolated git
/// worktrees and returns a structured Markdown report of diffs and merge outcomes.
pub struct BatchTool {
    runtime: Arc<BatchRuntime>,
}

impl BatchTool {
    pub fn new(runtime: Arc<BatchRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for BatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "batch".to_string(),
            description: "Execute multiple independent coding tasks concurrently in isolated git worktrees (one branch per task), capture their diffs, and optionally auto-merge non-conflicting changes back into the primary checkout while preserving any conflicting or unmerged branches.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_BATCH_TASKS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {
                                    "type": "string",
                                    "description": "Short task label for branch naming and reporting"
                                },
                                "prompt": {
                                    "type": "string",
                                    "description": "Self-contained coding instructions for this isolated worktree"
                                },
                                "max_steps": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "maximum": MAX_BATCH_TASK_STEPS,
                                    "description": "Maximum tool steps for this task (default: 20, max: 40)"
                                }
                            },
                            "required": ["label", "prompt"]
                        },
                        "description": "Independent tasks to execute in parallel isolated git worktrees (1 to 16 tasks)"
                    },
                    "concurrency": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_BATCH_CONCURRENCY,
                        "description": "Maximum concurrent worktrees (default: 4, max: 8)"
                    },
                    "merge": {
                        "type": "boolean",
                        "description": "Automatically merge clean non-conflicting worktree diffs into the primary checkout (default: false)"
                    },
                    "cleanup_unchanged": {
                        "type": "boolean",
                        "description": "Remove temporary worktrees that produced no changes (default: true)"
                    }
                },
                "required": ["tasks"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if !matches!(ctx.turn_mode, TurnMode::Agent) {
            return Err(ToolError::DisallowedInMode {
                name: "batch".to_string(),
            });
        }
        if ctx.sandbox_mode == SandboxMode::ReadOnly {
            return Err(ToolError::DisallowedInMode {
                name: "batch (sandbox=read-only)".to_string(),
            });
        }

        let arr = input
            .get("tasks")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::InvalidInput("missing array `tasks`".to_string()))?;
        if arr.is_empty() {
            return Err(ToolError::InvalidInput(
                "`tasks` must not be empty".to_string(),
            ));
        }
        if arr.len() > MAX_BATCH_TASKS {
            return Err(ToolError::InvalidInput(format!(
                "`tasks` cannot exceed {MAX_BATCH_TASKS} items (got {})",
                arr.len()
            )));
        }

        let mut specs = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            specs.push(parse_batch_task_spec(item, idx)?);
        }

        let concurrency = input
            .get("concurrency")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_BATCH_CONCURRENCY);
        let auto_merge = input.get("merge").and_then(Value::as_bool).unwrap_or(false);
        let cleanup_unchanged = input
            .get("cleanup_unchanged")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let report = self
            .runtime
            .run_batch(
                specs,
                concurrency,
                auto_merge,
                cleanup_unchanged,
                ctx.cancel.clone(),
            )
            .await;

        let markdown = report.format_markdown();
        if report.failed > 0 && report.succeeded == 0 {
            Ok(ToolOutput::error(markdown))
        } else {
            Ok(ToolOutput::text(markdown))
        }
    }
}

fn parse_batch_task_spec(item: &Value, index: usize) -> Result<BatchTaskSpec, ToolError> {
    let prompt = item
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidInput(format!(
                "batch task at index {index} must have a non-empty `prompt`"
            ))
        })?
        .to_string();
    let label = item
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("task-{}", index + 1), ToString::to_string);
    let max_steps = item
        .get("max_steps")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_BATCH_TASK_STEPS);

    Ok(BatchTaskSpec {
        label,
        prompt,
        max_steps,
    })
}

fn normalized_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_table_cell(raw: &str) -> String {
    raw.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_string();
    out.push_str("\n... (diff truncated)\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_llm::{LlmError, LlmRequest, StreamEvent};
    use perturn_protocol::{ContentBlock, Role, TokenUsage};
    use std::collections::HashMap;
    use std::fs;
    use std::process::{Command, Stdio};
    use tempfile::tempdir;

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_temp_git_repo() -> tempfile::TempDir {
        let dir = tempdir().expect("temp git repo");
        git(dir.path(), &["init"]);
        git(dir.path(), &["config", "user.email", "test@perturn.ai"]);
        git(dir.path(), &["config", "user.name", "Perturn Test"]);
        fs::write(dir.path().join("alpha.txt"), "alpha-v0\n").expect("seed alpha");
        fs::write(dir.path().join("beta.txt"), "beta-v0\n").expect("seed beta");
        fs::write(dir.path().join("shared.txt"), "shared-v0\n").expect("seed shared");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "initial"]);
        dir
    }

    /// Deterministic mock LLM that maps each task's user prompt to a `write` tool call on step 1
    /// and returns a completion summary on step 2 (after receiving the tool result).
    struct ScriptedWriteLlm {
        writes_by_prompt: HashMap<String, (String, String)>,
    }

    #[async_trait]
    impl LlmProvider for ScriptedWriteLlm {
        async fn stream(
            &self,
            req: &LlmRequest,
        ) -> Result<mpsc::Receiver<Result<StreamEvent, LlmError>>, LlmError> {
            let (tx, rx) = mpsc::channel(16);
            let has_tool_result = req.messages.iter().any(|m| m.role == Role::Tool);

            let user_prompt = req
                .messages
                .iter()
                .find(|m| m.role == Role::User)
                .and_then(|m| {
                    m.content.iter().find_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                })
                .unwrap_or("");

            if !has_tool_result
                && let Some((path, content)) = self.writes_by_prompt.get(user_prompt)
            {
                let call_id = format!("call-{}", Uuid::new_v4().simple());
                let args = json!({
                    "path": path,
                    "content": content,
                })
                .to_string();
                let _ = tx
                    .send(Ok(StreamEvent::ToolCallStart {
                        id: call_id.clone(),
                        name: "write".to_string(),
                    }))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::ToolCallArgsDelta {
                        id: call_id.clone(),
                        delta: args,
                    }))
                    .await;
                let _ = tx.send(Ok(StreamEvent::ToolCallEnd { id: call_id })).await;
                let _ = tx.send(Ok(StreamEvent::Usage(TokenUsage::default()))).await;
                let _ = tx
                    .send(Ok(StreamEvent::Done {
                        stop_reason: "tool_calls".to_string(),
                    }))
                    .await;
            } else {
                let summary = format!("Completed task for prompt: {user_prompt}");
                let _ = tx.send(Ok(StreamEvent::TextDelta(summary))).await;
                let _ = tx.send(Ok(StreamEvent::Usage(TokenUsage::default()))).await;
                let _ = tx
                    .send(Ok(StreamEvent::Done {
                        stop_reason: "stop".to_string(),
                    }))
                    .await;
            }
            Ok(rx)
        }
    }

    fn build_test_runtime(workspace: PathBuf, llm: Arc<dyn LlmProvider>) -> Arc<BatchRuntime> {
        let store = Arc::new(SqliteSessionStore::open_in_memory().expect("in-memory sqlite"));
        let parent = store
            .create_session(&workspace.to_string_lossy(), "Parent", "perturn/auto", None)
            .expect("parent session");
        let base_tools = Arc::new(ToolRegistry::with_builtins());

        Arc::new(
            BatchRuntime::new(
                parent.id,
                workspace,
                None,
                "perturn".to_string(),
                WireProtocol::OpenAiChat,
                "auto".to_string(),
                llm,
                base_tools,
                store,
            )
            .with_approval_policy(ApprovalPolicy::FullAuto),
        )
    }

    #[tokio::test]
    async fn parallel_worktrees_modify_distinct_and_new_files_and_auto_merge_cleanly() {
        let repo = init_temp_git_repo();
        let mut writes = HashMap::new();
        writes.insert(
            "update-alpha".to_string(),
            ("alpha.txt".to_string(), "alpha-v1\n".to_string()),
        );
        writes.insert(
            "update-beta".to_string(),
            ("beta.txt".to_string(), "beta-v1\n".to_string()),
        );
        writes.insert(
            "create-gamma".to_string(),
            ("sub/gamma.txt".to_string(), "gamma-brand-new\n".to_string()),
        );

        let llm: Arc<dyn LlmProvider> = Arc::new(ScriptedWriteLlm {
            writes_by_prompt: writes,
        });
        let rt = build_test_runtime(repo.path().to_path_buf(), llm);

        let specs = vec![
            BatchTaskSpec {
                label: "alpha".to_string(),
                prompt: "update-alpha".to_string(),
                max_steps: 10,
            },
            BatchTaskSpec {
                label: "beta".to_string(),
                prompt: "update-beta".to_string(),
                max_steps: 10,
            },
            BatchTaskSpec {
                label: "gamma".to_string(),
                prompt: "create-gamma".to_string(),
                max_steps: 10,
            },
        ];

        let report = rt
            .run_batch(specs, 3, true, true, CancellationToken::new())
            .await;

        assert_eq!(report.items.len(), 3);
        assert_eq!(report.succeeded, 3, "report: {report:?}");
        assert_eq!(report.failed, 0);
        assert_eq!(report.merged, 3);
        assert_eq!(report.cleaned_up, 3);

        for item in &report.items {
            assert!(!item.is_error, "item failed: {item:?}");
            assert!(item.cleaned_up, "expected worktree cleanup: {item:?}");
            if let Some(ref wt_path) = item.worktree_path {
                assert!(
                    !wt_path.exists(),
                    "worktree should be deleted: {}",
                    wt_path.display()
                );
            }
        }

        assert_eq!(
            fs::read_to_string(repo.path().join("alpha.txt"))
                .expect("read alpha")
                .replace("\r\n", "\n"),
            "alpha-v1\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("beta.txt"))
                .expect("read beta")
                .replace("\r\n", "\n"),
            "beta-v1\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("sub").join("gamma.txt"))
                .expect("read gamma")
                .replace("\r\n", "\n"),
            "gamma-brand-new\n"
        );

        let md = report.format_markdown();
        assert!(md.contains("Batch Worktree Report"));
        assert!(md.contains("alpha"));
        assert!(md.contains("gamma"));
    }

    #[tokio::test]
    async fn conflicting_parallel_edits_preserve_second_worktree_without_corrupting_main() {
        let repo = init_temp_git_repo();
        let mut writes = HashMap::new();
        writes.insert(
            "edit-shared-one".to_string(),
            (
                "shared.txt".to_string(),
                "shared-from-task-one\n".to_string(),
            ),
        );
        writes.insert(
            "edit-shared-two".to_string(),
            (
                "shared.txt".to_string(),
                "shared-from-task-two\n".to_string(),
            ),
        );

        let llm: Arc<dyn LlmProvider> = Arc::new(ScriptedWriteLlm {
            writes_by_prompt: writes,
        });
        let rt = build_test_runtime(repo.path().to_path_buf(), llm);

        let specs = vec![
            BatchTaskSpec {
                label: "first".to_string(),
                prompt: "edit-shared-one".to_string(),
                max_steps: 10,
            },
            BatchTaskSpec {
                label: "second".to_string(),
                prompt: "edit-shared-two".to_string(),
                max_steps: 10,
            },
        ];

        let report = rt
            .run_batch(specs, 2, true, true, CancellationToken::new())
            .await;

        assert_eq!(report.items.len(), 2);
        assert_eq!(report.succeeded, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.merged, 1);
        assert_eq!(report.cleaned_up, 1);

        let first = &report.items[0];
        let second = &report.items[1];

        assert!(first.cleaned_up);
        assert!(
            first
                .merge_status
                .as_deref()
                .is_some_and(|s| s.contains("Applied uncommitted worktree diff cleanly"))
        );

        assert!(!second.cleaned_up);
        let second_merge_msg = second
            .merge_status
            .as_deref()
            .expect("second item merge status");
        assert!(
            second_merge_msg.contains("merge failed") && second_merge_msg.contains("preserved"),
            "unexpected second merge status: {second_merge_msg}"
        );
        let preserved_path = second
            .worktree_path
            .as_ref()
            .expect("preserved worktree path");
        assert!(
            preserved_path.is_dir(),
            "conflicting worktree must remain on disk: {}",
            preserved_path.display()
        );

        // Main checkout must cleanly contain only the first task's edit (no corruption/conflict markers).
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt"))
                .expect("read shared")
                .replace("\r\n", "\n"),
            "shared-from-task-one\n"
        );

        // Clean up preserved test worktree so temp dir stays tidy.
        let handle = WorktreeHandle {
            path: preserved_path.clone(),
            branch: second.branch.clone(),
            repo_root: repo.path().to_path_buf(),
        };
        remove_worktree(&handle).expect("cleanup preserved worktree");
    }

    #[tokio::test]
    async fn batch_tool_enforces_mode_and_sandbox_guards() {
        let dir = tempdir().expect("workspace");
        let llm: Arc<dyn LlmProvider> = Arc::new(ScriptedWriteLlm {
            writes_by_prompt: HashMap::new(),
        });
        let rt = build_test_runtime(dir.path().to_path_buf(), llm);
        let tool = BatchTool::new(rt);

        let payload = json!({
            "tasks": [
                { "label": "t1", "prompt": "do something" }
            ]
        });

        let plan_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Plan);
        let err_plan = tool
            .execute(payload.clone(), &plan_ctx)
            .await
            .expect_err("Plan mode must reject batch");
        assert!(matches!(err_plan, ToolError::DisallowedInMode { .. }));

        let ask_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Ask);
        let err_ask = tool
            .execute(payload.clone(), &ask_ctx)
            .await
            .expect_err("Ask mode must reject batch");
        assert!(matches!(err_ask, ToolError::DisallowedInMode { .. }));

        let edit_ctx = ToolContext::new(
            dir.path().to_path_buf(),
            TurnMode::Edit {
                allowed_files: vec!["a.txt".to_string()],
            },
        );
        let err_edit = tool
            .execute(payload.clone(), &edit_ctx)
            .await
            .expect_err("Edit mode must reject batch");
        assert!(matches!(err_edit, ToolError::DisallowedInMode { .. }));

        let ro_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent)
            .with_sandbox_mode(SandboxMode::ReadOnly);
        let err_ro = tool
            .execute(payload, &ro_ctx)
            .await
            .expect_err("ReadOnly sandbox must reject batch");
        assert!(matches!(err_ro, ToolError::DisallowedInMode { .. }));

        let agent_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);
        let err_empty = tool
            .execute(json!({ "tasks": [] }), &agent_ctx)
            .await
            .expect_err("empty tasks must be rejected");
        assert!(matches!(err_empty, ToolError::InvalidInput(_)));

        let too_many: Vec<Value> = (0..=MAX_BATCH_TASKS)
            .map(|i| json!({ "label": format!("t{i}"), "prompt": "do work" }))
            .collect();
        let err_cap = tool
            .execute(json!({ "tasks": too_many }), &agent_ctx)
            .await
            .expect_err("tasks exceeding MAX_BATCH_TASKS must be rejected");
        assert!(matches!(err_cap, ToolError::InvalidInput(_)));
    }

    #[test]
    fn batch_tasks_file_parses_json_and_toml() {
        let dir = tempdir().expect("tasks dir");

        let json_path = dir.path().join("tasks.json");
        fs::write(
            &json_path,
            r#"{
                "tasks": [
                    { "label": "lint", "prompt": "Fix clippy warnings" },
                    { "label": "docs", "prompt": "Update README", "max_steps": 12 }
                ]
            }"#,
        )
        .expect("write json");

        let from_json = BatchTasksFile::load_from_path(&json_path).expect("load json");
        assert_eq!(from_json.tasks.len(), 2);
        assert_eq!(from_json.tasks[0].label, "lint");
        assert_eq!(from_json.tasks[0].max_steps, DEFAULT_BATCH_TASK_STEPS);
        assert_eq!(from_json.tasks[1].label, "docs");
        assert_eq!(from_json.tasks[1].max_steps, 12);

        let toml_path = dir.path().join("tasks.toml");
        fs::write(
            &toml_path,
            r#"
[[tasks]]
label = "tests"
prompt = "Add unit tests"

[[tasks]]
label = "refactor"
prompt = "Extract helper module"
max_steps = 30
"#,
        )
        .expect("write toml");

        let from_toml = BatchTasksFile::load_from_path(&toml_path).expect("load toml");
        assert_eq!(from_toml.tasks.len(), 2);
        assert_eq!(from_toml.tasks[0].label, "tests");
        assert_eq!(from_toml.tasks[0].max_steps, DEFAULT_BATCH_TASK_STEPS);
        assert_eq!(from_toml.tasks[1].label, "refactor");
        assert_eq!(from_toml.tasks[1].max_steps, 30);
    }
}
