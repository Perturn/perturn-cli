//! Native lightweight LSP (Language Server Protocol) client tool supporting
//! `definition`, `references`, `hover`, and `diagnostics` over stdio JSON-RPC 2.0
//! (`Content-Length: N\r\n\r\n` framing) with lazy per-language cached sessions.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use perturn_protocol::ToolResultContent;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::truncate::{DEFAULT_MAX_OUTPUT_BYTES, bound_output};
use crate::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};

const MAX_LSP_FRAME_BYTES: usize = 16 * 1024 * 1024;
const LSP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const POST_EDIT_DIAG_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_POST_EDIT_DIAGNOSTICS: usize = 15;

/// Resolved language server launch specification for a source file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanguageServerSpec {
    pub server_key: &'static str,
    pub language_id: &'static str,
    pub program: &'static str,
    pub args: &'static [&'static str],
}

/// Auto-detects the appropriate language server binary from a file's extension.
pub fn detect_language_server(path: &Path) -> Option<LanguageServerSpec> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(LanguageServerSpec {
            server_key: "rust-analyzer",
            language_id: "rust",
            program: "rust-analyzer",
            args: &[],
        }),
        "ts" => Some(LanguageServerSpec {
            server_key: "typescript-language-server",
            language_id: "typescript",
            program: "typescript-language-server",
            args: &["--stdio"],
        }),
        "tsx" => Some(LanguageServerSpec {
            server_key: "typescript-language-server",
            language_id: "typescriptreact",
            program: "typescript-language-server",
            args: &["--stdio"],
        }),
        "js" => Some(LanguageServerSpec {
            server_key: "typescript-language-server",
            language_id: "javascript",
            program: "typescript-language-server",
            args: &["--stdio"],
        }),
        "jsx" => Some(LanguageServerSpec {
            server_key: "typescript-language-server",
            language_id: "javascriptreact",
            program: "typescript-language-server",
            args: &["--stdio"],
        }),
        "py" => Some(LanguageServerSpec {
            server_key: "pyright-langserver",
            language_id: "python",
            program: "pyright-langserver",
            args: &["--stdio"],
        }),
        "go" => Some(LanguageServerSpec {
            server_key: "gopls",
            language_id: "go",
            program: "gopls",
            args: &[],
        }),
        _ => None,
    }
}

/// Encodes a JSON-RPC 2.0 message with standard LSP `Content-Length: N\r\n\r\n` framing.
pub fn encode_lsp_frame(payload: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut frame = Vec::with_capacity(header.len() + body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&body);
    frame
}

/// Decodes one LSP `Content-Length: N\r\n\r\n` framed JSON-RPC message from an async buffered reader.
pub async fn decode_lsp_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Value, String> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let read = reader
            .read_line(&mut header_line)
            .await
            .map_err(|e| format!("read LSP header: {e}"))?;
        if read == 0 {
            return Err("LSP server closed stdout stream".to_string());
        }
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = val
                .trim()
                .parse::<usize>()
                .map_err(|e| format!("invalid LSP Content-Length '{val}': {e}"))?;
            if parsed > MAX_LSP_FRAME_BYTES {
                return Err(format!(
                    "LSP frame exceeds {MAX_LSP_FRAME_BYTES} byte limit"
                ));
            }
            content_length = Some(parsed);
        }
    }

    let len = content_length.ok_or_else(|| "missing Content-Length header".to_string())?;
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| format!("read LSP body: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("parse LSP JSON payload: {e}"))
}

/// Converts a filesystem path to an RFC 8089 `file://` URI.
pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let without_verbatim = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let slash = without_verbatim.replace('\\', "/");
    let encoded = percent_encode_uri_path(&slash);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

struct LspSession {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    doc_versions: HashMap<String, i64>,
    diagnostics: HashMap<String, Vec<Value>>,
}

impl LspSession {
    async fn start(spec: LanguageServerSpec, workspace_root: &Path) -> Result<Self, String> {
        let mut cmd = Command::new(spec.program);
        cmd.args(spec.args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "language server '{}' is not installed or not in PATH",
                    spec.program
                )
            } else {
                format!("failed to launch language server '{}': {e}", spec.program)
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "LSP server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "LSP server stdout unavailable".to_string())?;

        let mut session = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            doc_versions: HashMap::new(),
            diagnostics: HashMap::new(),
        };

        let root_uri = path_to_file_uri(workspace_root);
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": workspace_root
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("workspace")
            }],
            "capabilities": {
                "textDocument": {
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "references": {},
                    "publishDiagnostics": {}
                }
            }
        });
        let _ = session.request("initialize", init_params).await?;
        session.notify("initialized", json!({})).await?;
        Ok(session)
    }

    async fn send_frame(&mut self, msg: &Value) -> Result<(), String> {
        let bytes = encode_lsp_frame(msg);
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|e| format!("write LSP stdin: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("flush LSP stdin: {e}"))
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.send_frame(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
        .await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let deadline = tokio::time::Instant::now() + LSP_REQUEST_TIMEOUT;
        self.request_until(method, params, deadline).await
    }

    async fn request_until(
        &mut self,
        method: &str,
        params: Value,
        deadline: tokio::time::Instant,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!("LSP request '{method}' timed out"));
        }
        tokio::time::timeout(
            remaining,
            self.send_frame(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            })),
        )
        .await
        .map_err(|_| format!("LSP request '{method}' timed out"))??;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("LSP request '{method}' timed out"));
            }
            let frame = tokio::time::timeout(remaining, decode_lsp_frame(&mut self.stdout))
                .await
                .map_err(|_| format!("LSP request '{method}' timed out"))??;

            self.capture_notification(&frame);

            if frame.get("id").and_then(Value::as_i64) == Some(id) {
                if let Some(err) = frame.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("LSP error");
                    return Err(format!("LSP '{method}' error: {msg}"));
                }
                return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    async fn sync_document(
        &mut self,
        uri: &str,
        language_id: &str,
        text: &str,
    ) -> Result<(), String> {
        if let Some(version) = self.doc_versions.get_mut(uri) {
            *version += 1;
            let next_ver = *version;
            self.diagnostics.remove(uri);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": next_ver },
                    "contentChanges": [{ "text": text }]
                }),
            )
            .await
        } else {
            self.doc_versions.insert(uri.to_string(), 1);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": text
                    }
                }),
            )
            .await
        }
    }

    async fn collect_diagnostics(&mut self, uri: &str) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + LSP_REQUEST_TIMEOUT;
        self.collect_diagnostics_until(uri, deadline).await
    }

    async fn collect_diagnostics_until(
        &mut self,
        uri: &str,
        deadline: tokio::time::Instant,
    ) -> Vec<Value> {
        if tokio::time::Instant::now() >= deadline {
            return Vec::new();
        }
        // Prefer pull diagnostics (LSP 3.17) when the server supports it.
        if let Ok(result) = self
            .request_until(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": uri } }),
                deadline,
            )
            .await
            && let Some(items) = result.get("items").and_then(Value::as_array)
        {
            return items.clone();
        }

        // Fall back to cached or incoming `textDocument/publishDiagnostics` notifications.
        if let Some(existing) = self.diagnostics.get(uri) {
            return existing.clone();
        }
        let publish_deadline =
            (tokio::time::Instant::now() + Duration::from_millis(1200)).min(deadline);
        while tokio::time::Instant::now() < publish_deadline {
            let remaining = publish_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, decode_lsp_frame(&mut self.stdout)).await {
                Ok(Ok(frame)) => {
                    self.capture_notification(&frame);
                    if let Some(items) = self.diagnostics.get(uri) {
                        return items.clone();
                    }
                }
                _ => break,
            }
        }
        self.diagnostics.get(uri).cloned().unwrap_or_default()
    }

    fn capture_notification(&mut self, frame: &Value) {
        if frame.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            && let Some(params) = frame.get("params")
            && let Some(uri) = params.get("uri").and_then(Value::as_str)
            && let Some(items) = params.get("diagnostics").and_then(Value::as_array)
        {
            self.diagnostics.insert(uri.to_string(), items.clone());
        }
    }
}

/// Shared lazy cache of running Language Server sessions keyed by workspace and server binary.
#[derive(Clone, Default)]
pub struct LspManager {
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<LspSession>>>>>,
}

impl LspManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn cache_key(spec: LanguageServerSpec, workspace_root: &Path) -> String {
        format!("{}::{}", workspace_root.display(), spec.server_key)
    }

    /// Returns `true` if a language server session for `(workspace_root, spec)` is already warm.
    pub async fn has_warm_session(&self, spec: LanguageServerSpec, workspace_root: &Path) -> bool {
        let key = Self::cache_key(spec, workspace_root);
        self.sessions.lock().await.contains_key(&key)
    }

    async fn get_or_start_session(
        &self,
        spec: LanguageServerSpec,
        workspace_root: &Path,
    ) -> Result<Arc<Mutex<LspSession>>, String> {
        let cache_key = Self::cache_key(spec, workspace_root);
        {
            let guard = self.sessions.lock().await;
            if let Some(existing) = guard.get(&cache_key) {
                return Ok(Arc::clone(existing));
            }
        }
        let started = Arc::new(Mutex::new(LspSession::start(spec, workspace_root).await?));
        let mut guard = self.sessions.lock().await;
        guard.insert(cache_key, Arc::clone(&started));
        Ok(started)
    }

    async fn evict_session(&self, spec: LanguageServerSpec, workspace_root: &Path) {
        let cache_key = Self::cache_key(spec, workspace_root);
        self.sessions.lock().await.remove(&cache_key);
    }

    /// Lightweight non-blocking post-edit diagnostics helper.
    ///
    /// Queries LSP only for files whose language server is already warm or installed on `PATH`,
    /// enforcing a tight 2-second per-file timeout so file edits never stall.
    pub async fn collect_post_edit_diagnostics(
        &self,
        workspace: &Path,
        paths: &[PathBuf],
    ) -> Option<String> {
        collect_post_edit_diagnostics(self, workspace, paths).await
    }
}

/// Lightweight non-blocking helper that collects post-edit LSP diagnostics for modified files.
///
/// Never spawns missing binaries and never surfaces errors when no language server is available.
/// Returns `None` when no LSP server applies or when zero diagnostics are reported.
pub async fn collect_post_edit_diagnostics(
    lsp: &LspManager,
    workspace: &Path,
    paths: &[PathBuf],
) -> Option<String> {
    if paths.is_empty() {
        return None;
    }

    let mut seen = Vec::with_capacity(paths.len());
    let mut collected: Vec<(String, Value)> = Vec::new();

    for path in paths {
        if seen.iter().any(|p: &PathBuf| p == path) || !path.is_file() {
            continue;
        }
        seen.push(path.clone());

        let Some(spec) = detect_language_server(path) else {
            continue;
        };
        if !lsp.has_warm_session(spec, workspace).await && !is_program_on_path(spec.program) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };

        let uri = path_to_file_uri(path);
        let rel = path
            .strip_prefix(workspace)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let deadline = tokio::time::Instant::now() + POST_EDIT_DIAG_TIMEOUT;
        let Ok(Ok(session_arc)) =
            tokio::time::timeout_at(deadline, lsp.get_or_start_session(spec, workspace)).await
        else {
            continue;
        };

        let Ok(mut session) = tokio::time::timeout_at(deadline, session_arc.lock()).await else {
            continue;
        };

        let synced = matches!(
            tokio::time::timeout_at(
                deadline,
                session.sync_document(&uri, spec.language_id, &text),
            )
            .await,
            Ok(Ok(()))
        );
        if !synced {
            drop(session);
            lsp.evict_session(spec, workspace).await;
            continue;
        }

        let items = session.collect_diagnostics_until(&uri, deadline).await;
        drop(session);
        for item in items {
            collected.push((rel.clone(), item));
        }
    }

    format_post_edit_diagnostics(&collected, MAX_POST_EDIT_DIAGNOSTICS)
}

/// Formats up to `max_items` post-edit diagnostics as `- rel/path.rs:42:5 [error] ...`.
///
/// Returns `None` when `entries` is empty.
pub fn format_post_edit_diagnostics(
    entries: &[(String, Value)],
    max_items: usize,
) -> Option<String> {
    if entries.is_empty() || max_items == 0 {
        return None;
    }
    let mut out = String::new();
    for (rel, diag) in entries.iter().take(max_items) {
        let sev = diagnostic_severity_label(diag);
        let start = diag.get("range").and_then(|r| r.get("start"));
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .map_or(1, |l| l + 1);
        let col = start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .map_or(1, |c| c + 1);
        let normalized_msg = diag
            .get("message")
            .and_then(Value::as_str)
            .map(|raw| raw.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(no message)".to_string());
        let _ = writeln!(out, "- {rel}:{line}:{col} [{sev}] {normalized_msg}");
    }
    if entries.len() > max_items {
        let remaining = entries.len() - max_items;
        let _ = writeln!(
            out,
            "... and {remaining} more diagnostic{}",
            if remaining == 1 { "" } else { "s" }
        );
    }
    Some(out.trim_end().to_string())
}

fn diagnostic_severity_label(diag: &Value) -> &'static str {
    match diag.get("severity").and_then(Value::as_u64) {
        Some(1) => "error",
        Some(2) => "warning",
        Some(3) => "info",
        Some(4) => "hint",
        _ => "diagnostic",
    }
}

fn is_program_on_path(program: &str) -> bool {
    let candidate = Path::new(program);
    if candidate.components().count() > 1 {
        return is_executable_file(candidate);
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts: Vec<String> = if candidate.extension().is_some() {
        vec![String::new()]
    } else {
        let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut list: Vec<String> = raw
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        list.insert(0, String::new());
        list
    };

    for dir in std::env::split_paths(&path_var) {
        #[cfg(windows)]
        {
            for ext in &exts {
                let full = dir.join(format!("{program}{ext}"));
                if is_executable_file(&full) {
                    return true;
                }
            }
        }
        #[cfg(not(windows))]
        {
            let full = dir.join(program);
            if is_executable_file(&full) {
                return true;
            }
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Native `lsp` tool (`read_only: true`) with lazy cached language server sessions.
#[derive(Default)]
pub struct LspTool;

impl LspTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for LspTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lsp".to_string(),
            description: "Query a local Language Server (rust-analyzer, typescript-language-server, pyright-langserver, gopls) for definition, references, hover, or diagnostics.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["definition", "references", "hover", "diagnostics"],
                        "description": "LSP operation to execute"
                    },
                    "path": { "type": "string", "description": "Workspace-relative path to the source file" },
                    "line": { "type": "integer", "minimum": 1, "description": "1-based line number (required for definition, references, hover)" },
                    "character": { "type": "integer", "minimum": 0, "description": "0-based character column offset (default 0)" }
                },
                "required": ["action", "path"]
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let action = input
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidInput("missing required string 'action'".into()))?;
        let path_str = input
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidInput("missing required string 'path'".into()))?;
        let abs = ctx.resolve_workspace_path(path_str)?;
        if !abs.is_file() {
            return Ok(ToolOutput::error(format!("file not found: {path_str}")));
        }

        let Some(spec) = detect_language_server(&abs) else {
            return Ok(ToolOutput::error(format!(
                "no configured language server for '{path_str}' (supported: .rs, .ts, .tsx, .js, .jsx, .py, .go)"
            )));
        };

        let text = fs::read_to_string(&abs)
            .map_err(|e| ToolError::Execution(format!("read {path_str}: {e}")))?;
        let uri = path_to_file_uri(&abs);

        let session_arc = match ctx
            .lsp
            .get_or_start_session(spec, &ctx.workspace_root)
            .await
        {
            Ok(s) => s,
            Err(reason) => return Ok(ToolOutput::error(reason)),
        };

        let mut session = session_arc.lock().await;
        if let Err(reason) = session.sync_document(&uri, spec.language_id, &text).await {
            return Ok(ToolOutput::error(reason));
        }

        let response = match action {
            "diagnostics" => {
                let items = session.collect_diagnostics(&uri).await;
                format_diagnostics(&ctx.display_rel(&abs), &items)
            }
            "definition" | "references" | "hover" => {
                match execute_position_action(
                    &mut session,
                    action,
                    &uri,
                    &input,
                    &ctx.workspace_root,
                )
                .await
                {
                    Ok(Ok(text)) => text,
                    Ok(Err(reason)) => return Ok(ToolOutput::error(reason)),
                    Err(tool_err) => return Err(tool_err),
                }
            }
            other => {
                return Err(ToolError::InvalidInput(format!(
                    "unknown lsp action '{other}' (expected definition, references, hover, or diagnostics)"
                )));
            }
        };

        let (bounded, overflow_path) = bound_output(&response, DEFAULT_MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            content: vec![ToolResultContent::Text { text: bounded }],
            is_error: false,
            diff: None,
            overflow_path,
        })
    }
}

async fn execute_position_action(
    session: &mut LspSession,
    action: &str,
    uri: &str,
    input: &Value,
    workspace_root: &Path,
) -> Result<Result<String, String>, ToolError> {
    let line_1based = input.get("line").and_then(Value::as_u64).ok_or_else(|| {
        ToolError::InvalidInput(format!("action '{action}' requires 1-based 'line'"))
    })?;
    if line_1based == 0 {
        return Err(ToolError::InvalidInput(
            "'line' must be 1-based (>= 1)".into(),
        ));
    }
    let character = input.get("character").and_then(Value::as_u64).unwrap_or(0);
    let position = json!({
        "line": line_1based - 1,
        "character": character
    });
    let result = match action {
        "definition" => {
            session
                .request(
                    "textDocument/definition",
                    json!({ "textDocument": { "uri": uri }, "position": position }),
                )
                .await
        }
        "references" => {
            session
                .request(
                    "textDocument/references",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": position,
                        "context": { "includeDeclaration": true }
                    }),
                )
                .await
        }
        "hover" => {
            session
                .request(
                    "textDocument/hover",
                    json!({ "textDocument": { "uri": uri }, "position": position }),
                )
                .await
        }
        _ => unreachable!(),
    };
    Ok(result.map(|val| match action {
        "hover" => format_hover(&val),
        _ => format_locations(&val, workspace_root),
    }))
}

fn format_locations(val: &Value, workspace_root: &Path) -> String {
    let items: Vec<&Value> = match val {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![val],
        _ => Vec::new(),
    };
    if items.is_empty() {
        return "No locations found.".to_string();
    }
    let mut out = String::new();
    for item in items {
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let start = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .or_else(|| item.get("targetRange"))
            .and_then(|r| r.get("start"));
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .map_or(1, |l| l + 1);
        let col = start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let display = uri_to_display_path(uri, workspace_root);
        let _ = writeln!(out, "{display}:{line}:{col}");
    }
    out.trim_end().to_string()
}

fn format_hover(val: &Value) -> String {
    let Some(contents) = val.get("contents") else {
        return "No hover information available.".to_string();
    };
    match contents {
        Value::String(s) => s.clone(),
        Value::Object(obj) => obj
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("No hover information available.")
            .to_string(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| match item {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o.get("value").and_then(Value::as_str).map(String::from),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                "No hover information available.".to_string()
            } else {
                parts.join("\n\n")
            }
        }
        _ => "No hover information available.".to_string(),
    }
}

fn format_diagnostics(display_path: &str, items: &[Value]) -> String {
    if items.is_empty() {
        return format!("No diagnostics reported for {display_path}.");
    }
    let mut out = format!("Diagnostics for {display_path} ({}):\n", items.len());
    for diag in items {
        let sev = match diag.get("severity").and_then(Value::as_u64) {
            Some(1) => "error",
            Some(2) => "warning",
            Some(3) => "info",
            Some(4) => "hint",
            _ => "diagnostic",
        };
        let start = diag.get("range").and_then(|r| r.get("start"));
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .map_or(1, |l| l + 1);
        let col = start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let msg = diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("(no message)");
        let _ = writeln!(out, "- [{sev}] {display_path}:{line}:{col} {msg}");
    }
    out.trim_end().to_string()
}

fn uri_to_display_path(uri: &str, workspace_root: &Path) -> String {
    let Some(stripped) = uri.strip_prefix("file://") else {
        return uri.to_string();
    };
    let decoded = percent_decode(stripped);
    let path_str =
        if cfg!(windows) && decoded.starts_with('/') && decoded.as_bytes().get(2) == Some(&b':') {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
    let candidate = PathBuf::from(path_str);
    candidate
        .strip_prefix(workspace_root)
        .unwrap_or(&candidate)
        .to_string_lossy()
        .replace('\\', "/")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lsp_content_length_framing_round_trips_utf8_and_multiple_frames() {
        let msg1 = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/hover",
            "params": { "note": "café 🦀" }
        });
        let msg2 = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": { "ok": true }
        });

        let mut wire = encode_lsp_frame(&msg1);
        // Add an extra Content-Type header before the second frame to verify header skipping.
        let body2 = serde_json::to_vec(&msg2).expect("serialize msg2");
        wire.extend_from_slice(
            format!(
                "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
                body2.len()
            )
            .as_bytes(),
        );
        wire.extend_from_slice(&body2);

        let mut reader = BufReader::new(wire.as_slice());
        let decoded1 = decode_lsp_frame(&mut reader).await.expect("decode 1");
        let decoded2 = decode_lsp_frame(&mut reader).await.expect("decode 2");
        assert_eq!(decoded1, msg1);
        assert_eq!(decoded2, msg2);
    }

    #[test]
    fn language_server_detection_covers_supported_extensions() {
        let rs = detect_language_server(Path::new("src/main.rs")).expect("rs");
        assert_eq!(rs.program, "rust-analyzer");
        assert_eq!(rs.language_id, "rust");

        for ext in ["ts", "tsx", "js", "jsx"] {
            let spec = detect_language_server(Path::new(&format!("app.{ext}"))).expect(ext);
            assert_eq!(spec.program, "typescript-language-server");
            assert_eq!(spec.args, &["--stdio"]);
        }

        let py = detect_language_server(Path::new("script.py")).expect("py");
        assert_eq!(py.program, "pyright-langserver");

        let go = detect_language_server(Path::new("main.go")).expect("go");
        assert_eq!(go.program, "gopls");

        assert!(detect_language_server(Path::new("README.md")).is_none());
    }

    #[tokio::test]
    async fn post_edit_diagnostics_returns_none_for_unknown_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let txt_path = dir.path().join("notes.txt");
        let unknown_path = dir.path().join("data.unknownext");
        fs::write(&txt_path, "plain text\n").expect("write txt");
        fs::write(&unknown_path, "raw data\n").expect("write unknown");

        let manager = LspManager::new();
        assert!(
            collect_post_edit_diagnostics(&manager, dir.path(), &[])
                .await
                .is_none()
        );
        assert!(
            collect_post_edit_diagnostics(&manager, dir.path(), &[txt_path, unknown_path])
                .await
                .is_none()
        );
    }

    #[test]
    fn post_edit_diagnostics_formats_lines_and_caps_at_limit() {
        assert!(format_post_edit_diagnostics(&[], 15).is_none());

        let sample = vec![
            (
                "src/main.rs".to_string(),
                json!({
                    "severity": 1,
                    "range": { "start": { "line": 41, "character": 4 } },
                    "message": "mismatched types:\n  expected `i32`, found `&str`"
                }),
            ),
            (
                "src/lib.rs".to_string(),
                json!({
                    "severity": 2,
                    "range": { "start": { "line": 9, "character": 0 } },
                    "message": "unused variable `x`"
                }),
            ),
        ];

        let formatted = format_post_edit_diagnostics(&sample, 15).expect("formatted diagnostics");
        assert_eq!(
            formatted,
            "- src/main.rs:42:5 [error] mismatched types: expected `i32`, found `&str`\n- src/lib.rs:10:1 [warning] unused variable `x`"
        );

        let many: Vec<(String, Value)> = (0..18)
            .map(|i| {
                (
                    "src/big.rs".to_string(),
                    json!({
                        "severity": 1,
                        "range": { "start": { "line": i, "character": 0 } },
                        "message": format!("error #{i}")
                    }),
                )
            })
            .collect();
        let capped = format_post_edit_diagnostics(&many, 15).expect("capped diagnostics");
        let lines: Vec<&str> = capped.lines().collect();
        assert_eq!(lines.len(), 16);
        assert_eq!(lines[0], "- src/big.rs:1:1 [error] error #0");
        assert_eq!(lines[14], "- src/big.rs:15:1 [error] error #14");
        assert_eq!(lines[15], "... and 3 more diagnostics");
    }
}
