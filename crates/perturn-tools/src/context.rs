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
/// Maximum symlink expansion hops allowed when resolving a workspace path (stops symlink loops).
const MAX_SYMLINK_HOPS: usize = 32;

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
        let expanded = expand_symlinks_bounded(&normalized, raw)?;
        let resolved = canonicalize_deepest_ancestor(&expanded)?;

        if !resolved.starts_with(&self.workspace_root) {
            return Err(ToolError::PathNotAllowed {
                path: raw.to_string(),
            });
        }
        Ok(resolved)
    }

    /// Checks whether `abs_path` may be mutated under the active [`SandboxMode`] and [`TurnMode`].
    pub fn check_write_allowed(&self, abs_path: &Path) -> Result<(), ToolError> {
        if self.sandbox_mode == SandboxMode::ReadOnly {
            return Err(ToolError::DisallowedInMode {
                name: "write (sandbox=read-only)".to_string(),
            });
        }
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

/// Resolves a symlink target relative to `link_path`'s parent directory, appends any remaining
/// path components, and lexically normalizes the resulting path.
fn resolve_symlink_target(link_path: &Path, target: &Path, remaining: &[Component<'_>]) -> PathBuf {
    let mut combined = if target.is_absolute() {
        target.to_path_buf()
    } else if let Some(parent) = link_path.parent() {
        parent.join(target)
    } else {
        target.to_path_buf()
    };
    for comp in remaining {
        combined.push(comp.as_os_str());
    }
    normalize_lexically(&combined)
}

/// Walks every prefix component of `normalized` via `symlink_metadata` (catching dangling symlinks
/// where `Path::exists()` returns `false`), expanding symlinks up to [`MAX_SYMLINK_HOPS`].
fn expand_symlinks_bounded(normalized: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    let mut current = normalized.to_path_buf();
    let mut hops = 0usize;

    loop {
        let comps: Vec<Component<'_>> = current.components().collect();
        let mut prefix = PathBuf::new();
        let mut expanded_next = None;

        for (idx, comp) in comps.iter().enumerate() {
            prefix.push(comp.as_os_str());
            if !matches!(comp, Component::Normal(_)) {
                continue;
            }
            match std::fs::symlink_metadata(&prefix) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err(ToolError::PathNotAllowed {
                            path: raw.to_string(),
                        });
                    }
                    let target = std::fs::read_link(&prefix)
                        .map_err(|e| ToolError::Execution(format!("read symlink: {e}")))?;
                    expanded_next =
                        Some(resolve_symlink_target(&prefix, &target, &comps[idx + 1..]));
                    break;
                }
                Ok(_) => {}
                Err(_) => {
                    // Component does not exist (and is not a dangling symlink); no deeper
                    // component can exist either.
                    break;
                }
            }
        }

        let Some(next) = expanded_next else {
            return Ok(current);
        };
        current = next;
    }
}

/// Canonicalizes `path` if it exists, or otherwise canonicalizes its deepest existing ancestor
/// and re-attaches the remaining non-existent suffix components.
fn canonicalize_deepest_ancestor(path: &Path) -> Result<PathBuf, ToolError> {
    if path.exists() {
        return path
            .canonicalize()
            .map_err(|e| ToolError::Execution(format!("resolve path: {e}")));
    }
    let mut ancestor = path;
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
    Ok(base)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn read_only_sandbox_blocks_write_even_in_agent_mode() {
        let dir = tempdir().expect("tempdir");
        let agent_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);
        let target = agent_ctx
            .resolve_workspace_path("file.txt")
            .expect("resolve target");

        assert!(agent_ctx.check_write_allowed(&target).is_ok());
        assert!(
            agent_ctx
                .with_sandbox_mode(SandboxMode::WorkspaceWrite)
                .check_write_allowed(&target)
                .is_ok()
        );

        let ro_ctx = agent_ctx.with_sandbox_mode(SandboxMode::ReadOnly);
        let err = ro_ctx
            .check_write_allowed(&target)
            .expect_err("read-only sandbox must block writes even in Agent mode");
        assert!(
            matches!(err, ToolError::DisallowedInMode { ref name } if name.contains("read-only")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn resolve_symlink_target_normalizes_relative_and_absolute_escapes() {
        let ws = Path::new("/workspace/project");
        let link = Path::new("/workspace/project/sub/escape");

        let rel_escape = resolve_symlink_target(link, Path::new("../../outside/new.txt"), &[]);
        assert_eq!(rel_escape, Path::new("/workspace/outside/new.txt"));
        assert!(!rel_escape.starts_with(ws));

        let abs_escape = resolve_symlink_target(
            link,
            Path::new("/etc/nonexistent"),
            &[Component::Normal(std::ffi::OsStr::new("child"))],
        );
        assert_eq!(abs_escape, Path::new("/etc/nonexistent/child"));
        assert!(!abs_escape.starts_with(ws));

        let rel_inside = resolve_symlink_target(link, Path::new("../ok.txt"), &[]);
        assert_eq!(rel_inside, Path::new("/workspace/project/ok.txt"));
        assert!(rel_inside.starts_with(ws));
    }

    #[test]
    fn dangling_symlink_pointing_outside_workspace_is_rejected() {
        let parent = tempdir().expect("parent tempdir");
        let ws_dir = parent.path().join("ws");
        std::fs::create_dir_all(&ws_dir).expect("mkdir ws");

        let outside_missing = parent.path().join("outside_secret_new.txt");
        let dangling_link = ws_dir.join("escape_link");

        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside_missing, &dangling_link);
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&outside_missing, &dangling_link);

        if let Err(err) = created {
            // Unprivileged Windows environments without Developer Mode may disallow symlink creation.
            #[cfg(windows)]
            if err.kind() == std::io::ErrorKind::PermissionDenied
                || err.raw_os_error() == Some(1314)
            {
                return;
            }
            panic!("failed to create test symlink: {err}");
        }

        let ctx = ToolContext::new(ws_dir.clone(), TurnMode::Agent);
        let err = ctx
            .resolve_workspace_path("escape_link")
            .expect_err("dangling symlink outside workspace must be rejected");
        assert!(
            matches!(err, ToolError::PathNotAllowed { .. }),
            "expected PathNotAllowed, got: {err:?}"
        );

        // Also verify a dangling symlink pointing *inside* the workspace resolves safely inside it.
        let inside_missing = ws_dir.join("inside_new.txt");
        let internal_link = ws_dir.join("internal_link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&inside_missing, &internal_link).expect("internal symlink");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&inside_missing, &internal_link)
            .expect("internal symlink");

        let ok = ctx
            .resolve_workspace_path("internal_link")
            .expect("internal dangling symlink should resolve inside workspace");
        assert!(ok.starts_with(&ctx.workspace_root));
        assert_eq!(ok.file_name(), Some(std::ffi::OsStr::new("inside_new.txt")));
    }
}
