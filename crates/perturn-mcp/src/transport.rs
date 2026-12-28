//! Native MCP JSON-RPC 2.0 transports: `stdio` (child process) and Streamable HTTP / SSE.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use perturn_auth::scrub_secrets;
use perturn_protocol::ToolResultContent;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::McpError;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Minimal baseline environment variables forwarded to spawned stdio MCP servers so child
/// processes cannot silently harvest parent API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
/// `AWS_*`, etc.).
const SAFE_STDIO_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "SYSTEMROOT",
    "COMSPEC",
    "PATHEXT",
    "LANG",
    "TERM",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Raw tool listing returned by an MCP server's `tools/list`.
#[derive(Debug, Clone)]
pub struct RemoteToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub read_only_hint: bool,
}

/// Raw result returned by an MCP server's `tools/call`.
#[derive(Debug, Clone)]
pub struct RemoteToolResult {
    pub content: Vec<ToolResultContent>,
    pub is_error: bool,
}

/// Connected MCP client session (either stdio or Streamable HTTP).
#[async_trait]
pub trait McpClient: Send + Sync {
    fn server_name(&self) -> &str;
    async fn list_tools(&self) -> Result<Vec<RemoteToolInfo>, McpError>;
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<RemoteToolResult, McpError>;
}

/// Stdio JSON-RPC 2.0 MCP client speaking newline-delimited JSON to a spawned server process.
pub struct StdioMcpClient {
    server_name: String,
    next_id: AtomicU64,
    io: Mutex<StdioProcess>,
}

struct StdioProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for StdioProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl StdioMcpClient {
    pub async fn connect(
        server_name: impl Into<String>,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Self, McpError> {
        let server_name = server_name.into();
        let mut cmd = Command::new(command);
        cmd.env_clear();
        for key in SAFE_STDIO_ENV_ALLOWLIST {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            McpError::Transport(format!("spawn MCP server '{server_name}' ({command}): {e}"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport("missing child stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("missing child stdout".to_string()))?;

        let client = Self {
            server_name,
            next_id: AtomicU64::new(1),
            io: Mutex::new(StdioProcess {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
        };

        client.initialize().await?;
        Ok(client)
    }

    async fn initialize(&self) -> Result<(), McpError> {
        let _ = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "perturn-cli",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await?;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&payload)
            .map_err(|e| McpError::Protocol(format!("encode notification: {e}")))?;
        line.push('\n');
        let mut guard = self.io.lock().await;
        guard
            .stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| McpError::Transport(format!("write stdin: {e}")))?;
        guard
            .stdin
            .flush()
            .await
            .map_err(|e| McpError::Transport(format!("flush stdin: {e}")))?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&req)
            .map_err(|e| McpError::Protocol(format!("encode request: {e}")))?;
        line.push('\n');

        let mut guard = self.io.lock().await;
        guard
            .stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| McpError::Transport(format!("write stdin: {e}")))?;
        guard
            .stdin
            .flush()
            .await
            .map_err(|e| McpError::Transport(format!("flush stdin: {e}")))?;

        let read_fut = async {
            let mut buf = String::new();
            loop {
                buf.clear();
                let n = guard
                    .stdout
                    .read_line(&mut buf)
                    .await
                    .map_err(|e| McpError::Transport(format!("read stdout: {e}")))?;
                if n == 0 {
                    return Err(McpError::Transport(format!(
                        "MCP server '{}' closed stdout",
                        self.server_name
                    )));
                }
                let trimmed = buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                // Skip server-initiated notifications (no matching `id`).
                if val.get("id").and_then(Value::as_u64) == Some(id) {
                    return extract_rpc_result(&val);
                }
            }
        };

        tokio::time::timeout(DEFAULT_RPC_TIMEOUT, read_fut)
            .await
            .map_err(|_| {
                McpError::Transport(format!(
                    "MCP server '{}' timed out on '{method}'",
                    self.server_name
                ))
            })?
    }
}

#[async_trait]
impl McpClient for StdioMcpClient {
    fn server_name(&self) -> &str {
        &self.server_name
    }

    async fn list_tools(&self) -> Result<Vec<RemoteToolInfo>, McpError> {
        let res = self.request("tools/list", json!({})).await?;
        Ok(parse_tools_list(&res))
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<RemoteToolResult, McpError> {
        let res = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(parse_tool_call_result(&res))
    }
}

/// Streamable HTTP / SSE MCP JSON-RPC 2.0 client.
pub struct StreamableHttpMcpClient {
    server_name: String,
    url: String,
    http: reqwest::Client,
    headers: HeaderMap,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl StreamableHttpMcpClient {
    pub async fn connect(
        server_name: impl Into<String>,
        url: impl Into<String>,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<Self, McpError> {
        let url = url.into();
        let mut builder = reqwest::Client::builder()
            .timeout(DEFAULT_RPC_TIMEOUT)
            .user_agent(format!("perturn-cli/{}", env!("CARGO_PKG_VERSION")));
        if url.starts_with("http://127.0.0.1")
            || url.starts_with("http://localhost")
            || url.starts_with("http://[::1]")
        {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| McpError::Transport(format!("build HTTP client: {e}")))?;

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        for (k, v) in extra_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }

        let client = Self {
            server_name: server_name.into(),
            url,
            http,
            headers,
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        };
        client.initialize().await?;
        Ok(client)
    }

    async fn initialize(&self) -> Result<(), McpError> {
        let _ = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "perturn-cli",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut req = self
            .http
            .post(&self.url)
            .headers(self.headers.clone())
            .json(&body);
        if let Some(sid) = self.session_id.lock().await.as_deref() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req.send().await.map_err(|e| {
            McpError::Transport(scrub_secrets(&format!("HTTP POST {}: {e}", self.url)))
        })?;

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().await = Some(sid.to_string());
        }

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = resp
            .text()
            .await
            .map_err(|e| McpError::Transport(scrub_secrets(&format!("read HTTP body: {e}"))))?;

        if !status.is_success() {
            let raw_snippet: String = text.chars().take(1024).collect();
            let scrubbed_snippet: String = scrub_secrets(&raw_snippet).chars().take(240).collect();
            return Err(McpError::Transport(format!(
                "HTTP {status} from MCP server '{}': {scrubbed_snippet}",
                self.server_name,
            )));
        }

        if content_type.contains("text/event-stream") {
            return parse_sse_jsonrpc(&text, id);
        }

        let val: Value = serde_json::from_str(&text)
            .map_err(|e| McpError::Protocol(format!("invalid JSON-RPC response: {e}")))?;
        extract_rpc_result(&val)
    }
}

#[async_trait]
impl McpClient for StreamableHttpMcpClient {
    fn server_name(&self) -> &str {
        &self.server_name
    }

    async fn list_tools(&self) -> Result<Vec<RemoteToolInfo>, McpError> {
        let res = self.request("tools/list", json!({})).await?;
        Ok(parse_tools_list(&res))
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<RemoteToolResult, McpError> {
        let res = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(parse_tool_call_result(&res))
    }
}

fn parse_sse_jsonrpc(raw: &str, expected_id: u64) -> Result<Value, McpError> {
    let mut data_buf = String::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            if !data_buf.is_empty() {
                if let Ok(val) = serde_json::from_str::<Value>(&data_buf)
                    && val.get("id").and_then(Value::as_u64) == Some(expected_id)
                {
                    return extract_rpc_result(&val);
                }
                data_buf.clear();
            }
            continue;
        }
        if let Some(d) = trimmed.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(d.trim_start());
        }
    }
    if !data_buf.is_empty()
        && let Ok(val) = serde_json::from_str::<Value>(&data_buf)
        && val.get("id").and_then(Value::as_u64) == Some(expected_id)
    {
        return extract_rpc_result(&val);
    }
    Err(McpError::Protocol(
        "SSE response ended without matching JSON-RPC result".to_string(),
    ))
}

fn extract_rpc_result(val: &Value) -> Result<Value, McpError> {
    if let Some(err) = val.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error");
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        return Err(McpError::Protocol(format!("RPC error {code}: {msg}")));
    }
    val.get("result").cloned().ok_or_else(|| {
        McpError::Protocol("missing `result` field in JSON-RPC response".to_string())
    })
}

fn parse_tools_list(result: &Value) -> Vec<RemoteToolInfo> {
    let Some(arr) = result.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let input_schema = item
                .get("inputSchema")
                .or_else(|| item.get("input_schema"))
                .cloned();
            let read_only_hint = item
                .get("annotations")
                .and_then(|a| a.get("readOnlyHint"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(RemoteToolInfo {
                name,
                description,
                input_schema,
                read_only_hint,
            })
        })
        .collect()
}

fn parse_tool_call_result(result: &Value) -> RemoteToolResult {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut content = Vec::new();
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        for item in arr {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        content.push(ToolResultContent::Text {
                            text: t.to_string(),
                        });
                    }
                }
                Some("image") => {
                    if let (Some(mime), Some(data)) = (
                        item.get("mimeType").and_then(Value::as_str),
                        item.get("data").and_then(Value::as_str),
                    ) {
                        content.push(ToolResultContent::Image {
                            media_type: mime.to_string(),
                            data_base64: data.to_string(),
                        });
                    }
                }
                _ => {
                    content.push(ToolResultContent::Text {
                        text: item.to_string(),
                    });
                }
            }
        }
    }
    if content.is_empty() {
        content.push(ToolResultContent::Text {
            text: result.to_string(),
        });
    }
    RemoteToolResult { content, is_error }
}
