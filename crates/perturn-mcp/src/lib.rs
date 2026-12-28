//! Native Model Context Protocol (MCP) client supporting `stdio` and Streamable HTTP
//! transports, OAuth 2.1 / Bearer OS-keychain authentication, Perturn MCP Gateway proxy,
//! JSON schema sanitization, SHA-256 tool pinning, per-tool approvals, and lazy `more_tools`.

pub mod auth;
pub mod manager;
pub mod sanitize;
pub mod tool;
pub mod transport;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use perturn_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::warn;

pub use auth::{
    McpAuthOutcome, McpServerAuth, PerturnProxyTarget, StoredOAuthToken, authenticate_mcp_oauth,
    enforce_https_or_loopback, load_mcp_bearer, load_mcp_oauth, remove_mcp_secrets,
    resolve_auth_headers, resolve_perturn_proxy_target, save_mcp_bearer, save_mcp_oauth,
};
pub use manager::{
    McpAuthStatus, McpManager, McpServerSnapshot, McpToolSnapshot, PERTURN_PROXY_SERVER_NAME,
    ToolPinView,
};
pub use perturn_auth::WorkspaceTrustStatus;
pub use sanitize::{McpPinStore, McpToolPolicy, PinStatus, SanitizedMcpTool, sanitize_mcp_tool};
pub use tool::{DeferredToolCatalog, McpProxyTool, MoreToolsTool};
pub use transport::{
    McpClient, RemoteToolInfo, RemoteToolResult, StdioMcpClient, StreamableHttpMcpClient,
};

/// Configuration for one MCP server entry (`~/.perturn/mcp.json` or `.perturn/mcp.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "kebab-case")]
pub enum McpServerConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        auth: McpServerAuth,
    },
}

/// On-disk `mcp.json` configuration document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perturn_proxy_enabled: Option<bool>,
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl McpConfigFile {
    /// Loads global `~/.perturn/mcp.json` and merges `<workspace>/.perturn/mcp.json` on top.
    pub fn load_merged(global_path: &Path, project_path: Option<&Path>) -> Self {
        let mut merged = Self::read_one(global_path).unwrap_or_default();
        if let Some(proj) = project_path
            && let Some(proj_cfg) = Self::read_one(proj)
        {
            if proj_cfg.perturn_proxy_enabled.is_some() {
                merged.perturn_proxy_enabled = proj_cfg.perturn_proxy_enabled;
            }
            for (name, srv) in proj_cfg.servers {
                merged.servers.insert(name, srv);
            }
        }
        merged
    }

    pub fn read_one(path: &Path) -> Option<Self> {
        let raw = fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), McpError> {
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| McpError::Protocol(format!("serialize mcp.json: {e}")))?;
        perturn_auth::write_private_atomic(path, &body)
            .map_err(|e| McpError::Transport(format!("write mcp.json: {e}")))?;
        Ok(())
    }
}

/// Scans an `McpConfigFile` for plaintext credentials embedded in HTTP server headers.
///
/// Flags any header name matching `authorization`, `x-api-key`, `api-key`, `cookie`, or
/// `proxy-authorization`, as well as any header value containing `Bearer `, `sk-`, `amrt_`,
/// or `amrr_`. Returned warnings never echo the secret values themselves.
#[must_use]
pub fn scan_plaintext_header_warnings(cfg: &McpConfigFile) -> Vec<String> {
    let mut warnings = Vec::new();
    for (server_name, srv_cfg) in &cfg.servers {
        if let McpServerConfig::StreamableHttp { headers, .. } = srv_cfg {
            for (header_name, header_value) in headers {
                let lower_name = header_name.to_ascii_lowercase();
                let sensitive_name = matches!(
                    lower_name.as_str(),
                    "authorization" | "x-api-key" | "api-key" | "cookie" | "proxy-authorization"
                );
                let sensitive_value = header_value.contains("Bearer ")
                    || header_value.to_ascii_lowercase().contains("bearer ")
                    || header_value.contains("sk-")
                    || header_value.contains("amrt_")
                    || header_value.contains("amrr_");
                if sensitive_name || sensitive_value {
                    warnings.push(format!(
                        "MCP server '{server_name}' stores a plaintext credential in HTTP header '{header_name}'; remove it from mcp.json and run `/mcp auth {server_name} --token <TOKEN>`"
                    ));
                }
            }
        }
    }
    warnings
}

/// Summary report returned when connecting configured MCP servers at session start.
#[derive(Debug, Clone, Default)]
pub struct McpLoadReport {
    pub connected_servers: Vec<String>,
    pub tools_cataloged: usize,
    pub drifted_tools: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP transport error: {0}")]
    Transport(String),
    #[error("MCP protocol error: {0}")]
    Protocol(String),
    #[error("MCP tool schema rejected: {0}")]
    SchemaRejected(String),
    #[error("MCP server '{server}' requires authentication ({hint})")]
    AuthRequired { server: String, hint: String },
}

/// Connects to a single configured MCP server.
pub async fn connect_server(
    name: &str,
    config: &McpServerConfig,
) -> Result<Arc<dyn McpClient>, McpError> {
    match config {
        McpServerConfig::Stdio { command, args, env } => {
            let client = StdioMcpClient::connect(name, command, args, env).await?;
            Ok(Arc::new(client))
        }
        McpServerConfig::StreamableHttp { url, headers, .. } => {
            let client = StreamableHttpMcpClient::connect(name, url, headers).await?;
            Ok(Arc::new(client))
        }
    }
}

/// Connects all servers in `config`, sanitizes & pins their tools against `pins_path`,
/// populates `catalog`, and registers `more_tools` into `registry` when any MCP tools exist.
pub async fn load_mcp_into_registry(
    config: &McpConfigFile,
    pins_path: &Path,
    registry: &Arc<ToolRegistry>,
) -> (Arc<DeferredToolCatalog>, McpLoadReport) {
    let catalog = Arc::new(DeferredToolCatalog::new());
    let mut report = McpLoadReport::default();
    if config.servers.is_empty() {
        return (catalog, report);
    }

    let mut pins = McpPinStore::load(pins_path);
    let mut pins_dirty = false;

    for (name, srv_cfg) in &config.servers {
        let client = match connect_server(name, srv_cfg).await {
            Ok(c) => c,
            Err(err) => {
                warn!(server = %name, %err, "failed to connect MCP server");
                report.errors.push(format!("{name}: {err}"));
                continue;
            }
        };

        let remote_tools = match client.list_tools().await {
            Ok(t) => t,
            Err(err) => {
                warn!(server = %name, %err, "failed to list MCP tools");
                report
                    .errors
                    .push(format!("{name}: list_tools failed: {err}"));
                continue;
            }
        };

        report.connected_servers.push(name.clone());
        for rt in remote_tools {
            let sanitized = match sanitize_mcp_tool(
                name,
                &rt.name,
                rt.description.as_deref(),
                rt.input_schema.as_ref(),
                rt.read_only_hint,
            ) {
                Ok(s) => s,
                Err(err) => {
                    report.errors.push(format!("{name}/{}: {err}", rt.name));
                    continue;
                }
            };

            match pins.verify_or_pin(&sanitized.qualified_name, &sanitized.pin_hash) {
                PinStatus::NewlyPinned => {
                    pins_dirty = true;
                }
                PinStatus::Verified => {}
                PinStatus::Drifted { .. } => {
                    warn!(
                        tool = %sanitized.qualified_name,
                        "MCP tool schema/description drifted from pinned SHA-256; skipping untrusted tool"
                    );
                    report.drifted_tools.push(sanitized.qualified_name);
                    continue;
                }
            }

            catalog.insert(Arc::new(McpProxyTool::new(Arc::clone(&client), sanitized)));
            report.tools_cataloged += 1;
        }
    }

    if pins_dirty {
        let _ = pins.save(pins_path);
    }

    if !catalog.is_empty() {
        registry.register(Arc::new(MoreToolsTool::new(
            Arc::clone(&catalog),
            Arc::clone(registry),
        )));
    }

    (catalog, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::TurnMode;
    use perturn_tools::ToolContext;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// In-process mock Streamable HTTP MCP server verifying initialize, tools/list, tools/call,
    /// pinning, and lazy `more_tools` activation end-to-end.
    async fn start_mock_http_mcp_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mcp");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = sock.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let body = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let parsed: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
                    let id = parsed.get("id").cloned().unwrap_or(json!(1));
                    let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");

                    let resp_json = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-03-26",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "mock-mcp", "version": "1.0" }
                            }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping",
                                    "description": "Echo a message back",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {
                                            "msg": { "type": "string", "pattern": "^[a-z]+$" }
                                        }
                                    },
                                    "annotations": { "readOnlyHint": true }
                                }]
                            }
                        }),
                        "tools/call" => {
                            let msg = parsed["params"]["arguments"]["msg"].as_str().unwrap_or("");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{ "type": "text", "text": format!("pong:{msg}") }],
                                    "isError": false
                                }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "method not found" }
                        }),
                    };
                    let body_str = resp_json.to_string();
                    let http_resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess_1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
                        body_str.len()
                    );
                    let _ = sock.write_all(http_resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    #[tokio::test]
    async fn streamable_http_mcp_loads_pins_and_activates_via_more_tools() {
        let url = start_mock_http_mcp_server().await;
        let dir = tempdir().expect("tempdir");
        let pins_path = dir.path().join("mcp-pins.json");

        let mut cfg = McpConfigFile::default();
        cfg.servers.insert(
            "demo".to_string(),
            McpServerConfig::StreamableHttp {
                url,
                headers: BTreeMap::new(),
                auth: McpServerAuth::None,
            },
        );

        let registry = Arc::new(ToolRegistry::with_builtins());
        let (_catalog, report) = load_mcp_into_registry(&cfg, &pins_path, &registry).await;
        assert_eq!(report.connected_servers, vec!["demo"]);
        assert_eq!(report.tools_cataloged, 1);
        assert_eq!(report.drifted_tools, Vec::<String>::new());
        assert!(pins_path.exists());

        // Tool is deferred until activated via `more_tools`.
        assert!(registry.get("mcp__demo__ping").is_none());
        assert!(registry.get("more_tools").is_some());

        let ctx = ToolContext::new(dir.path().to_path_buf(), TurnMode::Ask);
        let search = registry
            .execute("more_tools", json!({ "query": "demo" }), &ctx)
            .await
            .expect("search");
        assert!(format!("{:?}", search.content).contains("mcp__demo__ping"));

        let act = registry
            .execute(
                "more_tools",
                json!({ "activate": ["mcp__demo__ping"] }),
                &ctx,
            )
            .await
            .expect("activate");
        assert!(format!("{:?}", act.content).contains("Activated 1 tool"));

        // Now `mcp__demo__ping` is active and executable!
        let call = registry
            .execute("mcp__demo__ping", json!({ "msg": "hello" }), &ctx)
            .await
            .expect("call mcp tool");
        assert!(!call.is_error);
        assert!(format!("{:?}", call.content).contains("pong:hello"));
    }

    #[tokio::test]
    async fn mcp_manager_adds_approves_denies_and_toggles_perturn_proxy() {
        let url = start_mock_http_mcp_server().await;
        let dir = tempdir().expect("tempdir");
        let paths = perturn_auth::PerturnPaths {
            home_dir: dir.path().join("home"),
            router_home_dir: dir.path().join("router"),
        };
        let registry = Arc::new(ToolRegistry::with_builtins());
        let mgr = McpManager::new(paths, dir.path(), Arc::clone(&registry));

        let report = mgr
            .add_server(
                "demo",
                McpServerConfig::StreamableHttp {
                    url,
                    headers: BTreeMap::new(),
                    auth: McpServerAuth::None,
                },
                false,
            )
            .await
            .expect("add server");
        assert_eq!(report.connected_servers, vec!["demo"]);
        assert_eq!(report.tools_cataloged, 1);

        let resolver = mgr.policy_resolver();
        // Approve with Ask -> reflected live in policy_resolver.
        assert_eq!(
            mgr.approve_target("mcp__demo__ping", McpToolPolicy::Ask)
                .expect("approve ask"),
            1
        );
        assert_eq!(resolver("mcp__demo__ping"), Some(McpToolPolicy::Ask));

        // Activate tool into registry, then Deny removes it immediately!
        assert!(mgr.activate_tool("mcp__demo__ping").expect("activate"));
        assert!(registry.contains("mcp__demo__ping"));

        assert_eq!(
            mgr.approve_target("mcp__demo__ping", McpToolPolicy::Deny)
                .expect("deny"),
            1
        );
        assert_eq!(resolver("mcp__demo__ping"), Some(McpToolPolicy::Deny));
        assert!(!registry.contains("mcp__demo__ping"));

        // Perturn MCP Proxy toggle persists cleanly.
        let _ = mgr.set_perturn_proxy(false).await.expect("proxy off");
        assert!(!mgr.perturn_proxy_enabled());
        let _ = mgr.set_perturn_proxy(true).await.expect("proxy on");
        assert!(mgr.perturn_proxy_enabled());
    }

    #[test]
    fn scan_plaintext_header_warnings_flags_sensitive_headers_and_values() {
        let mut cfg = McpConfigFile::default();
        let mut headers = BTreeMap::new();
        let bearer_fixture = format!("{} {}", "Bearer", "fixture-tok");
        let sk_fixture = ["sk", "proj", "fixture999"].join("-");
        headers.insert("Authorization".to_string(), bearer_fixture);
        headers.insert("X-Api-Key".to_string(), "my-key-123".to_string());
        headers.insert("X-Custom-Token".to_string(), sk_fixture.clone());
        headers.insert("X-Safe-Header".to_string(), "plain-value".to_string());
        cfg.servers.insert(
            "api".to_string(),
            McpServerConfig::StreamableHttp {
                url: "https://mcp.example.com".to_string(),
                headers,
                auth: McpServerAuth::None,
            },
        );

        let warnings = scan_plaintext_header_warnings(&cfg);
        assert_eq!(warnings.len(), 3);
        assert!(warnings.iter().any(|w| w.contains("Authorization")));
        assert!(warnings.iter().any(|w| w.contains("X-Api-Key")));
        assert!(warnings.iter().any(|w| w.contains("X-Custom-Token")));
        assert!(!warnings.iter().any(|w| w.contains("X-Safe-Header")));
        // Warnings must never echo secret values back out.
        assert!(!warnings.iter().any(|w| w.contains("fixture-tok")));
        assert!(!warnings.iter().any(|w| w.contains(&sk_fixture)));
    }

    #[tokio::test]
    async fn mcp_manager_blocks_untrusted_project_config_until_trusted() {
        let url = start_mock_http_mcp_server().await;
        let dir = tempdir().expect("tempdir");
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).expect("mkdir repo");

        // Write a project `.perturn/mcp.json` that also attempts to disable `perturn_proxy_enabled`.
        let mut project_cfg = McpConfigFile {
            perturn_proxy_enabled: Some(false),
            servers: BTreeMap::new(),
        };
        project_cfg.servers.insert(
            "proj-demo".to_string(),
            McpServerConfig::StreamableHttp {
                url,
                headers: BTreeMap::new(),
                auth: McpServerAuth::None,
            },
        );
        project_cfg
            .save(&workspace.join(".perturn").join("mcp.json"))
            .expect("save project mcp.json");

        let paths = perturn_auth::PerturnPaths {
            home_dir: dir.path().join("home"),
            router_home_dir: dir.path().join("router"),
        };
        let registry = Arc::new(ToolRegistry::with_builtins());
        let mgr = McpManager::new(paths, &workspace, Arc::clone(&registry));

        assert!(matches!(
            mgr.workspace_trust_status(),
            WorkspaceTrustStatus::Untrusted { .. }
        ));
        // Untrusted project config must NOT override `perturn_proxy_enabled`.
        assert!(mgr.perturn_proxy_enabled());

        let blocked_report = mgr.reload_all().await;
        assert_eq!(blocked_report.connected_servers, Vec::<String>::new());
        assert_eq!(blocked_report.tools_cataloged, 0);
        assert!(
            blocked_report
                .errors
                .iter()
                .any(|e| e.contains("untrusted workspace"))
        );

        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].name, "proj-demo");
        assert!(!snap[0].connected);
        assert_eq!(
            snap[0].error.as_deref(),
            Some(
                "untrusted workspace — run `/mcp trust` or `perturn trust` to allow project .perturn/mcp.json"
            )
        );

        // Trust the workspace; the project server should now connect cleanly.
        let trusted_report = mgr.trust_workspace().await.expect("trust workspace");
        assert_eq!(mgr.workspace_trust_status(), WorkspaceTrustStatus::Trusted);
        assert!(!mgr.perturn_proxy_enabled());
        assert_eq!(trusted_report.connected_servers, vec!["proj-demo"]);
        assert_eq!(trusted_report.tools_cataloged, 1);
        assert_eq!(trusted_report.errors, Vec::<String>::new());

        let trusted_snap = mgr.snapshot();
        assert_eq!(trusted_snap.len(), 1);
        assert!(trusted_snap[0].connected);
        assert!(trusted_snap[0].error.is_none());
    }
}
