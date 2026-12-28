//! Tool execution context, workspace path guarding, read-before-edit tracking,
//! `TurnMode` write checks, and structured unified diff generation.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use perturn_protocol::{FileDiff, TurnMode, UiRequest, UiResponse};
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use tokio_util::sync::CancellationToken;

use crate::ToolError;
use crate::lsp::LspManager;
use crate::sandbox::SandboxMode;

/// Maximum unified diff size attached directly to tool results / approval cards.
const MAX_DIFF_BYTES: usize = 16 * 1024;

/// Structured task entry managed by the built-in `todo` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

/// Callback implemented by TUI / RPC / CLI to answer interactive `UiRequest`s (`ask_user`, approvals).
#[async_trait]
pub trait UiPromptHandler: Send + Sync {
    async fn prompt(&self, request: UiRequest) -> Option<UiResponse>;
}

/// Shared execution context passed into every tool invocation.
#[derive(Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    pub turn_mode: TurnMode,
    pub sandbox_mode: SandboxMode,
    pub read_tracker: Arc<Mutex<HashSet<PathBuf>>>,
    pub todos: Arc<Mutex<Vec<TodoItem>>>,
    pub ui_handler: Option<Arc<dyn UiPromptHandler>>,
    pub lsp: Arc<LspManager>,
    pub cancel: CancellationToken,
}

impl ToolContext {
    pub fn new(workspace_root: PathBuf, turn_mode: TurnMode) -> Self {
        let canonical = workspace_root.canonicalize().unwrap_or(workspace_root);
        Self {
            workspace_root: canonical,
            turn_mode,
            sandbox_mode: SandboxMode::Off,
            read_tracker: Arc::new(Mutex::new(HashSet::new())),
            todos: Arc::new(Mutex::new(Vec::new())),
            ui_handler: None,
            lsp: Arc::new(LspManager::new()),
            cancel: CancellationToken::new(),
        }
    }

    #[must_use]
    pub fn with_turn_mode(&self, mode: TurnMode) -> Self {
        let mut copy = self.clone();
        copy.turn_mode = mode;
        copy
    }

    #[must_use]
    pub fn with_sandbox_mode(&self, mode: SandboxMode) -> Self {
        let mut copy = self.clone();
        copy.sandbox_mode = mode;
        copy
    }

    /// Resolves a workspace-relative or absolute path and ensures it stays inside `workspace_root`.
    pub fn resolve_workspace_path(&self, raw: &str) -> Result<PathBuf, ToolError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ToolError::InvalidInput(
                "path must not be empty".to_string(),
            ));
        }
        let candidate = Path::new(trimmed);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.workspace_root.join(candidate)
        };
        let normalized = normalize_lexically(&joined);

        // If the target exists on disk, canonicalize it to defeat symlink escapes.
        let resolved = if normalized.exists() {
            normalized
                .canonicalize()
                .map_err(|e| ToolError::Execution(format!("resolve path: {e}")))?
        } else {
            // Canonicalize the deepest existing ancestor so symlinks on parent dirs are checked too.
            let mut ancestor = normalized.as_path();
            let mut suffix = Vec::new();
            while !ancestor.exists() {
                let Some(name) = ancestor.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = ancestor.parent() else {
                    break;
                };
                ancestor = parent;
            }
            let mut base = ancestor
                .canonicalize()
                .unwrap_or_else(|_| ancestor.to_path_buf());
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            base
        };

        if !resolved.starts_with(&self.workspace_root) {
            return Err(ToolError::PathNotAllowed {
                path: raw.to_string(),
            });
        }
        Ok(resolved)
    }

    /// Checks whether `abs_path` may be mutated under the active [`TurnMode`].
    pub fn check_write_allowed(&self, abs_path: &Path) -> Result<(), ToolError> {
        match &self.turn_mode {
            TurnMode::Agent => Ok(()),
            TurnMode::Ask | TurnMode::Plan => Err(ToolError::DisallowedInMode {
                name: "write/edit".to_string(),
            }),
            TurnMode::Edit { allowed_files } => {
                for allowed in allowed_files {
                    if let Ok(resolved) = self.resolve_workspace_path(allowed)
                        && resolved == abs_path
                    {
                        return Ok(());
                    }
                }
                Err(ToolError::PathNotAllowed {
                    path: self.display_rel(abs_path),
                })
            }
        }
    }

    pub fn record_read(&self, abs_path: &Path) {
        if let Ok(mut set) = self.read_tracker.lock() {
            set.insert(abs_path.to_path_buf());
        }
    }

    pub fn was_read(&self, abs_path: &Path) -> bool {
        self.read_tracker
            .lock()
            .is_ok_and(|set| set.contains(abs_path))
    }

    pub fn display_rel(&self, abs_path: &Path) -> String {
        abs_path
            .strip_prefix(&self.workspace_root)
            .unwrap_or(abs_path)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Computes a bounded unified [`FileDiff`] between `old` and `new`.
pub fn compute_file_diff(display_path: &str, old: &str, new: &str) -> FileDiff {
    let diff = TextDiff::from_lines(old, new);
    let mut unified = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{display_path}"), &format!("b/{display_path}"))
        .to_string();

    let mut added = 0usize;
    let mut removed = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }

    let truncated = unified.len() > MAX_DIFF_BYTES;
    if truncated {
        let mut end = MAX_DIFF_BYTES;
        while end > 0 && !unified.is_char_boundary(end) {
            end -= 1;
        }
        unified.truncate(end);
        unified.push_str("\n... (diff truncated)\n");
    }

    FileDiff {
        path: display_path.to_string(),
        unified_diff: unified,
        added_lines: added,
        removed_lines: removed,
        truncated,
    }
}
