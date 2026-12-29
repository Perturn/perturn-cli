//! Native coding tools (`read`, `write`, `edit`, `grep`, `glob`, `bash`, `todo`, `ask_user`,
//! `attach_image`, `web_fetch`, `web_search`, `lsp`, and background task runners)
//! with structured diff reporting, workspace path guarding, `TurnMode` enforcement, and bounded outputs.

pub mod background;
pub mod builtin;
pub mod context;
pub mod images;
pub mod lsp;
pub mod patch;
pub mod sandbox;
pub mod truncate;
pub mod web;
mod win_sandbox;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use perturn_protocol::{FileDiff, ToolResultContent, TurnMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use background::{
    BackgroundTaskInfo, BackgroundTaskManager, BackgroundTaskStatus, RunBackgroundTool,
    TaskOutputTool, TaskStopTool,
};
pub use builtin::{
    AskUserTool, AttachImageTool, BashTool, EditTool, GlobTool, GrepTool, ReadTool, TodoTool,
    WriteTool,
};
pub use context::{TodoItem, ToolContext, UiPromptHandler, compute_file_diff};
pub use images::{LoadedImage, MAX_IMAGE_LONG_EDGE, is_svg_path, load_image_or_svg};
pub use lsp::{LspManager, LspTool, collect_post_edit_diagnostics};
pub use patch::ApplyPatchTool;
pub use sandbox::{
    SCRUBBED_SECRET_ENV_VARS, SandboxBackend, SandboxCommand, SandboxMode, SandboxProcessGuard,
    WORKSPACE_ONLY_ALIAS, build_sandboxed_command, build_sandboxed_command_detailed,
    detect_sandbox_backend, is_sensitive_env_name,
};
pub use truncate::{DEFAULT_MAX_OUTPUT_BYTES, bound_output};
pub use web::{WebFetchTool, WebPolicy, WebSearchTool};

/// Static metadata describing a tool registered in the agent core.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Read-only tools can execute concurrently and are permitted in `TurnMode::Ask`.
    pub read_only: bool,
}

/// Structured result returned by a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<ToolResultContent>,
    pub is_error: bool,
    pub diff: Option<FileDiff>,
    pub overflow_path: Option<String>,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolResultContent::Text { text: text.into() }],
            is_error: false,
            diff: None,
            overflow_path: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ToolResultContent::Text {
                text: message.into(),
            }],
            is_error: true,
            diff: None,
            overflow_path: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid tool input: {0}")]
    InvalidInput(String),
    #[error("unknown tool '{name}'")]
    UnknownTool { name: String },
    #[error("tool '{name}' is not permitted in the active turn mode")]
    DisallowedInMode { name: String },
    #[error("path '{path}' is outside the allowed workspace or edit scope")]
    PathNotAllowed { path: String },
    #[error("tool execution failed: {0}")]
    Execution(String),
}

/// Async tool interface implemented by all built-in, MCP, and RPC-registered tools.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;
}

/// Central thread-safe registry of tools with mode-aware schema filtering, execution gating,
/// and dynamic activation (used by `more_tools` for lazy MCP tool loading).
#[derive(Default)]
pub struct ToolRegistry {
    tools: RwLock<BTreeMap<String, Arc<dyn Tool>>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry pre-populated with all built-in Perturn coding tools.
    pub fn with_builtins() -> Self {
        let reg = Self::new();
        reg.register(Arc::new(ReadTool));
        reg.register(Arc::new(WriteTool));
        reg.register(Arc::new(EditTool));
        reg.register(Arc::new(ApplyPatchTool));
        reg.register(Arc::new(GrepTool));
        reg.register(Arc::new(GlobTool));
        reg.register(Arc::new(BashTool));
        reg.register(Arc::new(TodoTool));
        reg.register(Arc::new(AskUserTool));
        reg.register(Arc::new(AttachImageTool));
        reg.register(Arc::new(WebFetchTool::new(WebPolicy::default())));
        reg.register(Arc::new(WebSearchTool::new(WebPolicy::default())));
        reg.register(Arc::new(LspTool::new()));
        reg
    }

    /// Registers managed background task tools (`run_background`, `task_output`, `task_stop`).
    pub fn register_background_tasks(&self, manager: Arc<BackgroundTaskManager>) {
        self.register(Arc::new(RunBackgroundTool::new(Arc::clone(&manager))));
        self.register(Arc::new(TaskOutputTool::new(Arc::clone(&manager))));
        self.register(Arc::new(TaskStopTool::new(manager)));
    }

    /// Registers or replaces a tool dynamically (safe through `&Arc<ToolRegistry>`).
    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        if let Ok(mut guard) = self.tools.write() {
            guard.insert(name, tool);
        }
    }

    /// Removes a dynamically registered tool by name (returns `true` if it was present).
    pub fn remove(&self, name: &str) -> bool {
        self.tools
            .write()
            .ok()
            .and_then(|mut guard| guard.remove(name))
            .is_some()
    }

    /// Removes all dynamically registered tools matching `predicate`.
    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) {
        if let Ok(mut guard) = self.tools.write() {
            guard.retain(|k, _| keep(k));
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools
            .read()
            .is_ok_and(|guard| guard.contains_key(name))
    }

    /// Creates a filtered clone of this registry containing only tools whose names are in `allowlist`
    /// (or all tools if `allowlist` is `None`), optionally restricted to `read_only` tools only.
    #[must_use]
    pub fn filtered_clone(&self, allowlist: Option<&[String]>, read_only_only: bool) -> Self {
        let out = Self::new();
        if let Ok(guard) = self.tools.read() {
            for (name, tool) in guard.iter() {
                if read_only_only && !tool.spec().read_only {
                    continue;
                }
                if let Some(allowed) = allowlist
                    && !allowed.iter().any(|a| a == name)
                {
                    continue;
                }
                out.register(Arc::clone(tool));
            }
        }
        out
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .read()
            .ok()
            .and_then(|guard| guard.get(name).cloned())
    }

    /// Returns true if `name` is permitted under `mode`.
    pub fn is_allowed_in_mode(&self, name: &str, mode: &TurnMode) -> bool {
        let Some(tool) = self.get(name) else {
            return false;
        };
        let spec = tool.spec();
        match mode {
            TurnMode::Agent => true,
            TurnMode::Ask | TurnMode::Plan => spec.read_only,
            TurnMode::Edit { .. } => {
                spec.read_only || matches!(name, "edit" | "write" | "apply_patch")
            }
        }
    }

    /// Returns tool specs visible to the LLM for `mode`.
    pub fn specs_for_mode(&self, mode: &TurnMode) -> Vec<ToolSpec> {
        let tools: Vec<Arc<dyn Tool>> = self
            .tools
            .read()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        tools
            .into_iter()
            .filter(|t| self.is_allowed_in_mode(&t.spec().name, mode))
            .map(|t| t.spec())
            .collect()
    }

    /// Executes `name` after verifying `ctx.turn_mode` permits it.
    pub async fn execute(
        &self,
        name: &str,
        input: Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let tool = self.get(name).ok_or_else(|| ToolError::UnknownTool {
            name: name.to_string(),
        })?;
        if !self.is_allowed_in_mode(name, &ctx.turn_mode) {
            return Err(ToolError::DisallowedInMode {
                name: name.to_string(),
            });
        }
        tool.execute(input, ctx).await
    }
}

/// Concise single-line human summary for a tool call's arguments.
pub fn summarize_tool_call(name: &str, input: &Value) -> String {
    if name == "apply_patch"
        && let Some(raw_patch) = input.get("patch").and_then(Value::as_str)
        && let Ok(paths) = patch::extract_patch_paths(raw_patch)
    {
        return match paths.as_slice() {
            [] => name.to_string(),
            [single] => format!("{name}({single})"),
            many => format!("{name}({} files)", many.len()),
        };
    }
    if let Some(obj) = input.as_object() {
        for key in ["path", "command", "pattern", "question", "action"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str)
                && !val.is_empty()
            {
                let clipped = if val.len() > 100 {
                    format!("{}...", &val[..97])
                } else {
                    val.to_string()
                };
                return format!("{name}({clipped})");
            }
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn read_before_edit_guard_and_structured_diff() {
        let dir = tempdir().expect("tempdir");
        std::fs::write(dir.path().join("hello.txt"), "hello world\n").expect("seed");
        let reg = ToolRegistry::with_builtins();
        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);

        // Editing before reading must be rejected with guidance.
        let denied = reg
            .execute(
                "edit",
                json!({"path": "hello.txt", "old_string": "world", "new_string": "rust"}),
                &ctx,
            )
            .await
            .expect("edit call");
        assert!(denied.is_error);

        // Read first, then edit succeeds and returns unified diff.
        let read_res = reg
            .execute("read", json!({"path": "hello.txt"}), &ctx)
            .await
            .expect("read");
        assert!(!read_res.is_error);

        let edited = reg
            .execute(
                "edit",
                json!({"path": "hello.txt", "old_string": "world", "new_string": "rust"}),
                &ctx,
            )
            .await
            .expect("edit");
        assert!(!edited.is_error);
        let diff = edited.diff.expect("file diff");
        assert_eq!(diff.added_lines, 1);
        assert_eq!(diff.removed_lines, 1);
        assert!(diff.unified_diff.contains("+hello rust"));
    }

    #[tokio::test]
    async fn turn_modes_enforce_ask_and_edit_file_scope() {
        let dir = tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), "one\n").expect("seed a");
        std::fs::write(dir.path().join("b.txt"), "two\n").expect("seed b");
        let reg = ToolRegistry::with_builtins();

        // Ask mode hides write/edit/bash and refuses execution.
        let ask_specs = reg.specs_for_mode(&TurnMode::Ask);
        assert!(ask_specs.iter().all(|s| s.read_only));
        let ask_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Ask);
        let err = reg
            .execute("write", json!({"path": "a.txt", "content": "x"}), &ask_ctx)
            .await
            .expect_err("ask must refuse write");
        assert!(matches!(err, ToolError::DisallowedInMode { .. }));

        // Edit mode allows only listed files and refuses bash + unlisted files.
        let edit_ctx = ToolContext::new(
            dir.path().to_path_buf(),
            TurnMode::Edit {
                allowed_files: vec!["a.txt".to_string()],
            },
        );
        let ok = reg
            .execute(
                "write",
                json!({"path": "a.txt", "content": "updated\n"}),
                &edit_ctx,
            )
            .await
            .expect("allowed file write");
        assert!(!ok.is_error);

        let blocked = reg
            .execute(
                "write",
                json!({"path": "b.txt", "content": "nope"}),
                &edit_ctx,
            )
            .await
            .expect_err("unlisted file blocked");
        assert!(matches!(blocked, ToolError::PathNotAllowed { .. }));

        let bash_blocked = reg
            .execute("bash", json!({"command": "echo hi"}), &edit_ctx)
            .await
            .expect_err("bash blocked in edit mode");
        assert!(matches!(bash_blocked, ToolError::DisallowedInMode { .. }));

        // apply_patch is blocked in Ask/Plan and enforces allowed_files across all patched paths in Edit mode.
        let patch_a =
            "*** Begin Patch\n*** Update File: a.txt\n@@\n-updated\n+patched\n*** End Patch";
        let patch_ask_err = reg
            .execute("apply_patch", json!({"patch": patch_a}), &ask_ctx)
            .await
            .expect_err("ask must refuse apply_patch");
        assert!(matches!(patch_ask_err, ToolError::DisallowedInMode { .. }));

        let plan_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Plan);
        let patch_plan_err = reg
            .execute("apply_patch", json!({"patch": patch_a}), &plan_ctx)
            .await
            .expect_err("plan must refuse apply_patch");
        assert!(matches!(patch_plan_err, ToolError::DisallowedInMode { .. }));

        // Allowed single-file patch in Edit mode succeeds (a.txt was written -> recorded as read).
        let patch_ok = reg
            .execute("apply_patch", json!({"patch": patch_a}), &edit_ctx)
            .await
            .expect("allowed file apply_patch");
        assert!(!patch_ok.is_error);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).expect("read a"),
            "patched\n"
        );

        // Multi-file patch touching unlisted b.txt must be rejected atomically with zero writes.
        let patch_ab = "*** Begin Patch\n*** Update File: a.txt\n@@\n-patched\n+nope\n*** Update File: b.txt\n@@\n-two\n+TWO\n*** End Patch";
        let patch_blocked = reg
            .execute("apply_patch", json!({"patch": patch_ab}), &edit_ctx)
            .await
            .expect_err("unlisted file in apply_patch blocked");
        assert!(matches!(patch_blocked, ToolError::PathNotAllowed { .. }));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).expect("read a unchanged"),
            "patched\n"
        );
    }

    #[tokio::test]
    async fn grep_and_glob_find_workspace_files() {
        let dir = tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir");
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn perturn_rocks() {}\n")
            .expect("write");
        let reg = ToolRegistry::with_builtins();
        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Ask);

        let g = reg
            .execute("glob", json!({"pattern": "**/*.rs"}), &ctx)
            .await
            .expect("glob");
        assert!(format!("{:?}", g.content).contains("src/lib.rs"));

        let s = reg
            .execute("grep", json!({"pattern": "perturn_rocks"}), &ctx)
            .await
            .expect("grep");
        assert!(format!("{:?}", s.content).contains("src/lib.rs:1"));
    }

    #[tokio::test]
    async fn bash_executes_and_blocks_watch_commands() {
        let dir = tempdir().expect("tempdir");
        let reg = ToolRegistry::with_builtins();
        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);

        let res = reg
            .execute("bash", json!({"command": "echo hello_perturn"}), &ctx)
            .await
            .expect("bash echo");
        assert!(!res.is_error);
        assert!(format!("{:?}", res.content).contains("hello_perturn"));

        let blocked = reg
            .execute("bash", json!({"command": "npm run dev"}), &ctx)
            .await
            .expect("bash daemon guard");
        assert!(blocked.is_error);
    }
}
