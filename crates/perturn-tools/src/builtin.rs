//! Built-in native coding tools: `read`, `write`, `edit`, `grep`, `glob`, `bash`, `todo`, `ask_user`, `attach_image`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use globset::Glob;
use grep_regex::RegexMatcher;
use grep_searcher::Searcher;
use grep_searcher::sinks::UTF8;
use ignore::WalkBuilder;
use perturn_protocol::{ToolResultContent, UiRequest, UiResponse};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::context::{TodoItem, ToolContext, compute_file_diff};
use crate::images::load_image_or_svg;
use crate::lsp::collect_post_edit_diagnostics;
use crate::sandbox::{
    SandboxBackend, SandboxCommand, SandboxMode, SandboxProcessGuard,
    build_sandboxed_command_detailed,
};
use crate::truncate::{DEFAULT_MAX_OUTPUT_BYTES, bound_output};
use crate::{Tool, ToolError, ToolOutput, ToolSpec};

// ---- read ----

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".to_string(),
            description: "Read a file in the workspace with 1-based line numbers, or load an image file. Supports optional offset (1-based start line) and limit (max lines).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root" },
                    "offset": { "type": "integer", "minimum": 1, "description": "1-based start line" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Maximum lines to return (default 400)" }
                },
                "required": ["path"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = require_str(&input, "path")?;
        let abs = ctx.resolve_workspace_path(path_str)?;
        if !abs.exists() {
            return Ok(ToolOutput::error(format!("file not found: {path_str}")));
        }
        if abs.is_dir() {
            return Ok(ToolOutput::error(format!(
                "'{path_str}' is a directory; use `glob` to list files"
            )));
        }

        if let Some(mime) = image_mime_for(&abs) {
            let bytes = fs::read(&abs)
                .map_err(|e| ToolError::Execution(format!("read image {path_str}: {e}")))?;
            ctx.record_read(&abs);
            return Ok(ToolOutput {
                content: vec![
                    ToolResultContent::Text {
                        text: format!(
                            "Loaded image {} ({} bytes)",
                            ctx.display_rel(&abs),
                            bytes.len()
                        ),
                    },
                    ToolResultContent::Image {
                        media_type: mime.to_string(),
                        data_base64: STANDARD.encode(bytes),
                    },
                ],
                is_error: false,
                diff: None,
                overflow_path: None,
            });
        }

        let raw =
            fs::read(&abs).map_err(|e| ToolError::Execution(format!("read {path_str}: {e}")))?;
        if raw.iter().take(8_192).any(|&b| b == 0) {
            return Ok(ToolOutput::error(format!(
                "'{path_str}' appears to be a binary file ({} bytes)",
                raw.len()
            )));
        }

        let text = String::from_utf8_lossy(&raw);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let offset = usize::try_from(input.get("offset").and_then(Value::as_u64).unwrap_or(1))
            .unwrap_or(1)
            .max(1);
        let limit = usize::try_from(input.get("limit").and_then(Value::as_u64).unwrap_or(400))
            .unwrap_or(400)
            .clamp(1, 2_000);

        let start_idx = (offset - 1).min(total);
        let end_idx = (start_idx + limit).min(total);
        let mut out = format!(
            "File: {} (showing lines {}-{} of {})\n",
            ctx.display_rel(&abs),
            if total == 0 { 0 } else { start_idx + 1 },
            end_idx,
            total
        );
        for (i, line) in lines[start_idx..end_idx].iter().enumerate() {
            let _ = writeln!(out, "{:>5} | {line}", start_idx + i + 1);
        }

        ctx.record_read(&abs);
        let (bounded, overflow_path) = bound_output(&out, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff: None,
            overflow_path,
        })
    }
}

fn image_mime_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

// ---- write ----

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".to_string(),
            description: "Create or overwrite a file inside the workspace, creating parent directories as needed.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root" },
                    "content": { "type": "string", "description": "Full file content to write" }
                },
                "required": ["path", "content"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = require_str(&input, "path")?;
        let content = require_str(&input, "content")?;
        let abs = ctx.resolve_workspace_path(path_str)?;
        ctx.check_write_allowed(&abs)?;

        let old = fs::read_to_string(&abs).unwrap_or_default();
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ToolError::Execution(format!("create parent dirs: {e}")))?;
        }
        fs::write(&abs, content)
            .map_err(|e| ToolError::Execution(format!("write {path_str}: {e}")))?;
        ctx.record_read(&abs);

        let rel = ctx.display_rel(&abs);
        let diff = compute_file_diff(&rel, &old, content);
        let mut text = format!(
            "Wrote {rel} (+{} -{} lines)",
            diff.added_lines, diff.removed_lines
        );
        if let Some(diags) =
            collect_post_edit_diagnostics(&ctx.lsp, &ctx.workspace_root, std::slice::from_ref(&abs))
                .await
        {
            let _ = write!(text, "\n\nLSP diagnostics:\n{diags}");
        }
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text }],
            is_error: false,
            diff: Some(diff),
            overflow_path: None,
        })
    }
}

// ---- edit ----

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".to_string(),
            description: "Replace an exact string in an existing workspace file. You must `read` the file first. Fails if `old_string` is not unique unless `replace_all` is true.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root" },
                    "old_string": { "type": "string", "description": "Exact existing text to replace" },
                    "new_string": { "type": "string", "description": "Replacement text" },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = require_str(&input, "path")?;
        let old_str = require_str(&input, "old_string")?;
        let new_str = require_str(&input, "new_string")?;
        let replace_all = input
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if old_str.is_empty() {
            return Err(ToolError::InvalidInput(
                "old_string must not be empty".to_string(),
            ));
        }

        let abs = ctx.resolve_workspace_path(path_str)?;
        ctx.check_write_allowed(&abs)?;
        if !abs.exists() {
            return Ok(ToolOutput::error(format!("file not found: {path_str}")));
        }
        if !ctx.was_read(&abs) {
            return Ok(ToolOutput::error(format!(
                "read '{path_str}' before editing it so you have its exact current contents"
            )));
        }

        let before = fs::read_to_string(&abs)
            .map_err(|e| ToolError::Execution(format!("read {path_str}: {e}")))?;
        let count = before.matches(old_str).count();
        if count == 0 {
            return Ok(ToolOutput::error(format!(
                "old_string was not found in {path_str}"
            )));
        }
        if count > 1 && !replace_all {
            return Ok(ToolOutput::error(format!(
                "old_string matched {count} places in {path_str}; include more surrounding context or pass replace_all: true"
            )));
        }

        let after = if replace_all {
            before.replace(old_str, new_str)
        } else {
            before.replacen(old_str, new_str, 1)
        };

        fs::write(&abs, &after)
            .map_err(|e| ToolError::Execution(format!("write {path_str}: {e}")))?;

        let rel = ctx.display_rel(&abs);
        let diff = compute_file_diff(&rel, &before, &after);
        let mut text = format!(
            "Edited {rel} ({count} replacement{}, +{} -{} lines)",
            if count == 1 { "" } else { "s" },
            diff.added_lines,
            diff.removed_lines
        );
        if let Some(diags) =
            collect_post_edit_diagnostics(&ctx.lsp, &ctx.workspace_root, std::slice::from_ref(&abs))
                .await
        {
            let _ = write!(text, "\n\nLSP diagnostics:\n{diags}");
        }
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text }],
            is_error: false,
            diff: Some(diff),
            overflow_path: None,
        })
    }
}

// ---- grep ----

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".to_string(),
            description: "Search file contents in the workspace using a Rust regex (ripgrep engine, respects .gitignore).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression pattern" },
                    "path": { "type": "string", "description": "Optional subdirectory or file to scope search" },
                    "glob": { "type": "string", "description": "Optional filename glob filter (e.g. '*.rs')" },
                    "max_matches": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum matching lines to return (default 100)" }
                },
                "required": ["pattern"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let pattern = require_str(&input, "pattern")?;
        let root = match input.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => ctx.resolve_workspace_path(p)?,
            _ => ctx.workspace_root.clone(),
        };
        let glob_matcher = match input.get("glob").and_then(Value::as_str) {
            Some(g) if !g.trim().is_empty() => Some(
                Glob::new(g)
                    .map_err(|e| ToolError::InvalidInput(format!("invalid glob '{g}': {e}")))?
                    .compile_matcher(),
            ),
            _ => None,
        };
        let max_matches = usize::try_from(
            input
                .get("max_matches")
                .and_then(Value::as_u64)
                .unwrap_or(100),
        )
        .unwrap_or(100)
        .clamp(1, 500);

        let matcher = RegexMatcher::new(pattern)
            .map_err(|e| ToolError::InvalidInput(format!("invalid regex '{pattern}': {e}")))?;

        let mut results = Vec::new();
        let mut hit_cap = false;
        let mut searcher = Searcher::new();

        for entry in WalkBuilder::new(&root)
            .hidden(true)
            .git_ignore(true)
            .build()
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            if let Some(ref gm) = glob_matcher {
                let rel = ctx.display_rel(path);
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !gm.is_match(&rel) && !gm.is_match(name) {
                    continue;
                }
            }

            let rel = ctx.display_rel(path);
            let _ = searcher.search_path(
                &matcher,
                path,
                UTF8(|line_num, line| {
                    if results.len() >= max_matches {
                        hit_cap = true;
                        return Ok(false);
                    }
                    let clean = line.trim_end_matches(['\r', '\n']);
                    results.push(format!("{rel}:{line_num}: {clean}"));
                    Ok(true)
                }),
            );
            if hit_cap {
                break;
            }
        }

        if results.is_empty() {
            return Ok(ToolOutput::text(format!("No matches for /{pattern}/")));
        }

        let mut text = results.join("\n");
        if hit_cap {
            let _ = write!(text, "\n... (capped at {max_matches} matches)");
        }
        let (bounded, overflow_path) = bound_output(&text, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff: None,
            overflow_path,
        })
    }
}

// ---- glob ----

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".to_string(),
            description:
                "Find files in the workspace matching a glob pattern (respects .gitignore)."
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern (e.g. '**/*.rs', 'src/*.ts')" },
                    "path": { "type": "string", "description": "Optional subdirectory to search" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Max files to return (default 200)" }
                },
                "required": ["pattern"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let pattern = require_str(&input, "pattern")?;
        let root = match input.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => ctx.resolve_workspace_path(p)?,
            _ => ctx.workspace_root.clone(),
        };
        let limit = usize::try_from(input.get("limit").and_then(Value::as_u64).unwrap_or(200))
            .unwrap_or(200)
            .clamp(1, 1_000);

        let matcher = Glob::new(pattern)
            .map_err(|e| ToolError::InvalidInput(format!("invalid glob '{pattern}': {e}")))?
            .compile_matcher();

        let mut files = Vec::new();
        for entry in WalkBuilder::new(&root)
            .hidden(true)
            .git_ignore(true)
            .build()
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let rel = ctx.display_rel(entry.path());
            let name = entry
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if matcher.is_match(&rel) || matcher.is_match(name) {
                files.push(rel);
                if files.len() >= limit {
                    break;
                }
            }
        }
        files.sort();

        if files.is_empty() {
            return Ok(ToolOutput::text(format!(
                "No files matched glob '{pattern}'"
            )));
        }
        Ok(ToolOutput::text(files.join("\n")))
    }
}

// ---- bash ----

pub struct BashTool;

/// Heuristic guard preventing obvious infinite watch/dev-server processes from hanging a turn.
fn looks_like_foreground_daemon(cmd: &str) -> Option<&'static str> {
    let lower = cmd.to_ascii_lowercase();
    for (needle, hint) in [
        ("npm run dev", "dev server would block the turn"),
        ("pnpm dev", "dev server would block the turn"),
        ("vite dev", "dev server would block the turn"),
        ("cargo watch", "watch loop would never exit"),
        (" --watch", "watch mode would never exit"),
        ("tail -f", "follow mode would never exit"),
    ] {
        if lower.contains(needle) {
            return Some(hint);
        }
    }
    None
}

/// Maximum bytes read from each of stdout and stderr for a single `bash` invocation (2 MiB).
const MAX_BASH_STREAM_BYTES: u64 = 2 * 1024 * 1024;

async fn read_bounded_stream<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    limit: u64,
) -> std::io::Result<(Vec<u8>, bool)> {
    let Some(pipe) = pipe else {
        return Ok((Vec::new(), false));
    };
    let mut buf = Vec::new();
    let mut limited = pipe.take(limit.saturating_add(1));
    limited.read_to_end(&mut buf).await?;
    let limit_usize = usize::try_from(limit).unwrap_or(usize::MAX);
    if buf.len() > limit_usize {
        buf.truncate(limit_usize);
        Ok((buf, true))
    } else {
        Ok((buf, false))
    }
}

fn build_bash_command(command: &str, ctx: &ToolContext) -> SandboxCommand {
    let mut built =
        build_sandboxed_command_detailed(command, &ctx.workspace_root, ctx.sandbox_mode);
    built
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    built
}

fn format_bash_output(
    fallback_reason: Option<&str>,
    code: i32,
    stdout_bytes: &[u8],
    stdout_truncated: bool,
    stderr_bytes: &[u8],
    stderr_truncated: bool,
) -> String {
    let stdout = String::from_utf8_lossy(stdout_bytes);
    let stderr = String::from_utf8_lossy(stderr_bytes);
    let mut combined = String::new();
    if let Some(note) = fallback_reason {
        let _ = writeln!(combined, "[sandbox note: {note}]");
    }
    let _ = writeln!(combined, "exit_code: {code}");
    if !stdout.is_empty() {
        combined.push_str(&stdout);
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    if stdout_truncated {
        combined.push_str("... (stdout truncated at 2 MiB)\n");
    }
    if !stderr.is_empty() || stderr_truncated {
        combined.push_str("--- stderr ---\n");
        combined.push_str(&stderr);
        if stderr_truncated {
            if !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str("... (stderr truncated at 2 MiB)\n");
        }
    }
    combined
}

enum BashRunOutcome {
    Completed(std::process::ExitStatus, Vec<u8>, bool, Vec<u8>, bool),
    WaitError(std::io::Error),
    TimedOut,
    Aborted,
}

async fn wait_bash_child(
    child: &mut tokio::process::Child,
    stdout_pipe: Option<tokio::process::ChildStdout>,
    stderr_pipe: Option<tokio::process::ChildStderr>,
    timeout_secs: u64,
    cancel: &tokio_util::sync::CancellationToken,
) -> BashRunOutcome {
    let run_fut = async {
        let (stdout_res, stderr_res, status_res) = tokio::join!(
            read_bounded_stream(stdout_pipe, MAX_BASH_STREAM_BYTES),
            read_bounded_stream(stderr_pipe, MAX_BASH_STREAM_BYTES),
            child.wait(),
        );
        let (stdout_bytes, stdout_truncated) = stdout_res?;
        let (stderr_bytes, stderr_truncated) = stderr_res?;
        let status = status_res?;
        Ok::<_, std::io::Error>((
            status,
            stdout_bytes,
            stdout_truncated,
            stderr_bytes,
            stderr_truncated,
        ))
    };

    tokio::select! {
        () = cancel.cancelled() => BashRunOutcome::Aborted,
        res = tokio::time::timeout(Duration::from_secs(timeout_secs), run_fut) => {
            match res {
                Ok(Ok((status, stdout_bytes, stdout_truncated, stderr_bytes, stderr_truncated))) => {
                    BashRunOutcome::Completed(
                        status,
                        stdout_bytes,
                        stdout_truncated,
                        stderr_bytes,
                        stderr_truncated,
                    )
                }
                Ok(Err(e)) => BashRunOutcome::WaitError(e),
                Err(_) => BashRunOutcome::TimedOut,
            }
        }
    }
}

#[async_trait]
impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".to_string(),
            description: "Execute a shell command in the workspace directory with a timeout. Returns exit code, stdout, and stderr.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Timeout in seconds (default 120)" }
                },
                "required": ["command"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let command = require_str(&input, "command")?;
        if let Some(reason) = looks_like_foreground_daemon(command) {
            return Ok(ToolOutput::error(format!(
                "refused command ({reason}); run a finite check/test command instead"
            )));
        }

        let timeout_secs = input
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(1, 600);

        let mut built = build_bash_command(command, ctx);
        if ctx.sandbox_mode != SandboxMode::Off
            && built.backend == SandboxBackend::FallbackUnwrapped
        {
            return Ok(ToolOutput::error(format!(
                "sandbox {} requested but no OS sandbox backend is available: {}",
                ctx.sandbox_mode,
                built.fallback_reason.as_deref().unwrap_or("unavailable")
            )));
        }

        let sandbox_guard = SandboxProcessGuard::prepare(ctx.sandbox_mode)
            .map_err(|err| ToolError::Execution(format!("prepare sandbox process guard: {err}")))?;
        let mut child = built
            .command
            .spawn()
            .map_err(|e| ToolError::Execution(format!("spawn shell: {e}")))?;
        if let Err(err) = sandbox_guard.attach(&mut child) {
            sandbox_guard.terminate();
            let _ = child.kill().await;
            return Err(ToolError::Execution(format!(
                "attach sandbox process guard: {err}"
            )));
        }
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let outcome = wait_bash_child(
            &mut child,
            stdout_pipe,
            stderr_pipe,
            timeout_secs,
            &ctx.cancel,
        )
        .await;

        let (status, stdout_bytes, stdout_truncated, stderr_bytes, stderr_truncated) = match outcome
        {
            BashRunOutcome::Completed(s, out, out_t, err, err_t) => (s, out, out_t, err, err_t),
            BashRunOutcome::Aborted => {
                sandbox_guard.terminate();
                let _ = child.kill().await;
                return Ok(ToolOutput::error("command aborted"));
            }
            BashRunOutcome::TimedOut => {
                sandbox_guard.terminate();
                let _ = child.kill().await;
                return Ok(ToolOutput::error(format!(
                    "command timed out after {timeout_secs}s"
                )));
            }
            BashRunOutcome::WaitError(e) => {
                sandbox_guard.terminate();
                let _ = child.kill().await;
                return Err(ToolError::Execution(format!("wait shell: {e}")));
            }
        };
        drop(sandbox_guard);

        let combined = format_bash_output(
            built.fallback_reason.as_deref(),
            status.code().unwrap_or(-1),
            &stdout_bytes,
            stdout_truncated,
            &stderr_bytes,
            stderr_truncated,
        );

        let (bounded, overflow_path) = bound_output(&combined, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: !status.success(),
            diff: None,
            overflow_path,
        })
    }
}

// ---- todo ----

pub struct TodoTool;

#[async_trait]
impl Tool for TodoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo".to_string(),
            description: "Read or update the session's structured task list.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["read", "write"] },
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "content": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "done"] }
                            },
                            "required": ["id", "content", "status"]
                        }
                    }
                },
                "required": ["action"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let action = require_str(&input, "action")?;
        match action {
            "read" => {
                let items = ctx
                    .todos
                    .lock()
                    .map_err(|_| ToolError::Execution("todo lock poisoned".to_string()))?
                    .clone();
                let json_str = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into());
                Ok(ToolOutput::text(json_str))
            }
            "write" => {
                let raw_items = input
                    .get("items")
                    .cloned()
                    .ok_or_else(|| ToolError::InvalidInput("items array required".to_string()))?;
                let parsed: Vec<TodoItem> = serde_json::from_value(raw_items)
                    .map_err(|e| ToolError::InvalidInput(format!("invalid todo items: {e}")))?;
                let count = parsed.len();
                *ctx.todos
                    .lock()
                    .map_err(|_| ToolError::Execution("todo lock poisoned".to_string()))? = parsed;
                Ok(ToolOutput::text(format!(
                    "Updated todo list ({count} items)"
                )))
            }
            other => Err(ToolError::InvalidInput(format!(
                "unknown todo action '{other}'"
            ))),
        }
    }
}

// ---- ask_user ----

pub struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".to_string(),
            description:
                "Ask the user a clarifying question (free-text input or multiple-choice selection)."
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string" },
                    "options": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["question"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let question = require_str(&input, "question")?;
        let Some(handler) = &ctx.ui_handler else {
            return Ok(ToolOutput::error(
                "no interactive user is attached in this headless session; proceed with reasonable defaults",
            ));
        };

        let options: Vec<String> = input
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let request_id = uuid::Uuid::new_v4().to_string();
        let req = if options.is_empty() {
            UiRequest::Input {
                request_id,
                title: question.to_string(),
                placeholder: None,
            }
        } else {
            UiRequest::Select {
                request_id,
                title: question.to_string(),
                options: options.clone(),
            }
        };

        match handler.prompt(req).await {
            Some(UiResponse::Input { value: Some(v), .. }) => Ok(ToolOutput::text(v)),
            Some(UiResponse::Select {
                selected_index: Some(idx),
                ..
            }) => Ok(ToolOutput::text(
                options
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| format!("option #{idx}")),
            )),
            _ => Ok(ToolOutput::error("user cancelled the question")),
        }
    }
}

// ---- attach_image ----

pub struct AttachImageTool;

#[async_trait]
impl Tool for AttachImageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "attach_image".to_string(),
            description: "Load an image file (PNG, JPEG, WebP, GIF, or SVG) from disk, rasterize SVGs cleanly to PNG, display it inline in the user's terminal, and attach it to the conversation for visual inspection.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative or absolute path to a PNG, JPEG, WebP, GIF, or SVG file"
                    },
                    "caption": {
                        "type": "string",
                        "description": "Optional short caption to label the inline image preview"
                    }
                },
                "required": ["path"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = require_str(&input, "path")?;
        let abs = ctx.resolve_workspace_path(path_str)?;
        if !abs.exists() {
            return Ok(ToolOutput::error(format!("image not found: {path_str}")));
        }
        if abs.is_dir() {
            return Ok(ToolOutput::error(format!(
                "'{path_str}' is a directory, not an image file"
            )));
        }

        let loaded = match load_image_or_svg(&abs) {
            Ok(img) => img,
            Err(err) => return Ok(ToolOutput::error(format!("attach_image failed: {err}"))),
        };
        ctx.record_read(&abs);

        let caption = input
            .get("caption")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let caption_suffix = caption.map_or_else(String::new, |c| format!(" — {c}"));
        let summary = format!(
            "Attached image {} ({}x{}, {}){caption_suffix}",
            ctx.display_rel(&abs),
            loaded.width,
            loaded.height,
            loaded.media_type
        );

        Ok(ToolOutput {
            content: vec![
                ToolResultContent::Text { text: summary },
                ToolResultContent::Image {
                    media_type: loaded.media_type,
                    data_base64: loaded.data_base64,
                },
            ],
            is_error: false,
            diff: None,
            overflow_path: None,
        })
    }
}

fn require_str<'a>(input: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    input
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidInput(format!("missing string field '{field}'")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    use perturn_protocol::TurnMode;
    use tempfile::tempdir;

    #[tokio::test]
    async fn bash_tool_scrubs_openai_api_key_in_workspace_write_mode() {
        let dir = tempdir().expect("tempdir");
        let off_ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Agent);
        let ws_ctx = off_ctx.with_sandbox_mode(SandboxMode::WorkspaceWrite);
        assert_eq!(off_ctx.sandbox_mode, SandboxMode::Off);
        assert_eq!(ws_ctx.sandbox_mode, SandboxMode::WorkspaceWrite);

        let off_built = build_bash_command("echo ok", &off_ctx);
        assert_eq!(off_built.backend, SandboxBackend::None);
        assert!(
            !off_built
                .command
                .as_std()
                .get_envs()
                .any(|(k, v)| k == OsStr::new("OPENAI_API_KEY") && v.is_none())
        );

        let ws_built = build_bash_command("echo ok", &ws_ctx);
        assert_ne!(ws_built.backend, SandboxBackend::None);
        assert!(
            ws_built
                .command
                .as_std()
                .get_envs()
                .any(|(k, v)| k == OsStr::new("OPENAI_API_KEY") && v.is_none()),
            "expected BashTool to scrub OPENAI_API_KEY in WorkspaceWrite mode"
        );

        let check_cmd = if cfg!(windows) {
            "if ($env:OPENAI_API_KEY) { Write-Output 'LEAKED' } else { Write-Output 'SCRUBBED' }"
        } else {
            "if [ -n \"${OPENAI_API_KEY:-}\" ]; then echo LEAKED; else echo SCRUBBED; fi"
        };
        let res = BashTool
            .execute(json!({"command": check_cmd}), &ws_ctx)
            .await
            .expect("bash workspace-write execution");
        let rendered = format!("{:?}", res.content);
        if ws_built.backend == SandboxBackend::FallbackUnwrapped {
            assert!(res.is_error, "expected fail-closed error when unwrapped");
            assert!(
                rendered.contains("no OS sandbox backend is available"),
                "output was: {rendered}"
            );
        } else {
            assert!(!res.is_error, "unexpected error output: {:?}", res.content);
            assert!(rendered.contains("SCRUBBED"), "output was: {rendered}");
            assert!(!rendered.contains("LEAKED"), "output was: {rendered}");
            if ws_built.fallback_reason.is_some() {
                assert!(
                    rendered.contains("[sandbox note:"),
                    "expected sandbox note in output: {rendered}"
                );
            }
        }
    }

    #[tokio::test]
    async fn read_bounded_stream_caps_output_at_limit() {
        let payload = vec![b'a'; 128];
        let (within, trunc_within) = read_bounded_stream(Some(payload.as_slice()), 128)
            .await
            .expect("within limit");
        assert_eq!(within.len(), 128);
        assert!(!trunc_within);

        let (capped, trunc_over) = read_bounded_stream(Some(payload.as_slice()), 64)
            .await
            .expect("over limit");
        assert_eq!(capped.len(), 64);
        assert!(trunc_over);
    }
}
