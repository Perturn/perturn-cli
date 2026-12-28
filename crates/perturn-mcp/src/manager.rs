//! Live runtime MCP Manager unifying global/project `mcp.json`, Perturn's native MCP Gateway
//! proxy (`<team_url>/mcp`), OAuth 2.1 / Bearer OS-keychain authentication, per-tool approval
//! policies (`Allow` / `Ask` / `Deny`), SHA-256 drift checks, and hot reloading inside TUI & CLI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use perturn_auth::{
    PerturnPaths, RemoteRouter, WorkspaceTrustStatus, WorkspaceTrustStore, open_browser,
};
use perturn_tools::{Tool, ToolRegistry};
use tracing::warn;

use crate::auth::{
    McpAuthOutcome, McpServerAuth, authenticate_mcp_oauth, load_mcp_bearer, load_mcp_oauth,
    remove_mcp_secrets, resolve_auth_headers, resolve_perturn_proxy_target, save_mcp_bearer,
};
use crate::sanitize::{McpPinStore, McpToolPolicy, PinStatus, SanitizedMcpTool, sanitize_mcp_tool};
use crate::tool::{DeferredToolCatalog, McpProxyTool, MoreToolsTool};
use crate::transport::McpClient;
use crate::{McpConfigFile, McpError, McpLoadReport, McpServerConfig, connect_server};

/// Reserved server name for Perturn's native MCP Gateway proxy (`<team_url>/mcp`).
pub const PERTURN_PROXY_SERVER_NAME: &str = "perturn";

/// Authentication state displayed in `/mcp` and `perturn mcp list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthStatus {
    None,
    Authenticated,
    NeedsAuth,
}

/// Pin state for one discovered MCP tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPinView {
    Verified,
    NewlyPinned,
    Drifted,
}

/// Snapshot of a single MCP tool for UI rendering (TUI modal & CLI output).
#[derive(Debug, Clone)]
pub struct McpToolSnapshot {
    pub server_name: String,
    pub remote_name: String,
    pub qualified_name: String,
    pub description: String,
    pub read_only: bool,
    pub pin_hash: String,
    pub pin_status: ToolPinView,
    pub policy: McpToolPolicy,
    pub active: bool,
}

/// Snapshot of a single configured (or Perturn Proxy) MCP server for UI rendering.
#[derive(Debug, Clone)]
pub struct McpServerSnapshot {
    pub name: String,
    pub transport_label: String,
    pub scope: String,
    pub is_perturn_proxy: bool,
    pub connected: bool,
    pub auth_status: McpAuthStatus,
    pub error: Option<String>,
    pub tools: Vec<McpToolSnapshot>,
}

struct DiscoveredEntry {
    client: Arc<dyn McpClient>,
    sanitized: SanitizedMcpTool,
    pin_status: ToolPinView,
}

/// Runtime manager driving live MCP connections, Perturn MCP Proxy, auth, and tool approvals.
pub struct McpManager {
    paths: PerturnPaths,
    workspace: PathBuf,
    global_mcp_path: PathBuf,
    project_mcp_path: PathBuf,
    pins_path: PathBuf,
    registry: Arc<ToolRegistry>,
    catalog: Arc<DeferredToolCatalog>,
    pins: Arc<RwLock<McpPinStore>>,
    servers_state: Mutex<Vec<McpServerSnapshot>>,
    discovered: Mutex<BTreeMap<String, DiscoveredEntry>>,
}

/// Dynamic callback returning any user-configured policy override for a qualified MCP tool name.
pub type McpPolicyResolver = Arc<dyn Fn(&str) -> Option<McpToolPolicy> + Send + Sync>;

impl McpManager {
    pub fn new(paths: PerturnPaths, workspace: &Path, registry: Arc<ToolRegistry>) -> Self {
        let global_mcp_path = paths.home_dir.join("mcp.json");
        let project_mcp_path = workspace.join(".perturn").join("mcp.json");
        let pins_path = paths.home_dir.join("mcp-pins.json");
        let pins = McpPinStore::load(&pins_path);
        Self {
            paths,
            workspace: workspace.to_path_buf(),
            global_mcp_path,
            project_mcp_path,
            pins_path,
            registry,
            catalog: Arc::new(DeferredToolCatalog::new()),
            pins: Arc::new(RwLock::new(pins)),
            servers_state: Mutex::new(Vec::new()),
            discovered: Mutex::new(BTreeMap::new()),
        }
    }

    /// Evaluates the workspace trust gate for `<workspace>/.perturn/`.
    #[must_use]
    pub fn workspace_trust_status(&self) -> WorkspaceTrustStatus {
        WorkspaceTrustStore::load(&self.paths.home_dir).check(&self.workspace)
    }

    fn is_project_trusted(&self) -> bool {
        !matches!(
            self.workspace_trust_status(),
            WorkspaceTrustStatus::Untrusted { .. } | WorkspaceTrustStatus::Changed { .. }
        )
    }

    /// Explicitly trusts the current workspace's `.perturn/` config digest and reloads MCP servers.
    pub async fn trust_workspace(&self) -> Result<McpLoadReport, McpError> {
        let mut store = WorkspaceTrustStore::load(&self.paths.home_dir);
        store
            .trust_workspace(&self.paths.home_dir, &self.workspace)
            .map_err(|e| McpError::Transport(format!("save workspace trust: {e}")))?;
        Ok(self.reload_all().await)
    }

    pub fn catalog(&self) -> Arc<DeferredToolCatalog> {
        Arc::clone(&self.catalog)
    }

    pub fn global_mcp_path(&self) -> &Path {
        &self.global_mcp_path
    }

    pub fn project_mcp_path(&self) -> &Path {
        &self.project_mcp_path
    }

    /// Returns a live per-tool policy resolver callback for `ApprovalEngine`.
    pub fn policy_resolver(&self) -> McpPolicyResolver {
        let pins = Arc::clone(&self.pins);
        Arc::new(move |tool_name: &str| {
            if !tool_name.starts_with("mcp__") {
                return None;
            }
            pins.read().ok().and_then(|p| p.policy_for(tool_name))
        })
    }

    /// Returns whether Perturn's MCP Proxy is currently enabled (defaults to `true` when logged in).
    pub fn perturn_proxy_enabled(&self) -> bool {
        let project_path = self
            .is_project_trusted()
            .then_some(self.project_mcp_path.as_path());
        let cfg = McpConfigFile::load_merged(&self.global_mcp_path, project_path);
        cfg.perturn_proxy_enabled.unwrap_or(true)
    }

    /// Returns a snapshot of all configured servers (including Perturn MCP Proxy when logged in)
    /// and their discovered tools, pin statuses, and approval policies.
    pub fn snapshot(&self) -> Vec<McpServerSnapshot> {
        let mut list = self
            .servers_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let pins_guard = self.pins.read().ok();
        for srv in &mut list {
            for tool in &mut srv.tools {
                if let Some(p) = pins_guard.as_deref() {
                    tool.policy = p.effective_policy(&tool.qualified_name, tool.read_only);
                }
                tool.active = self.registry.contains(&tool.qualified_name);
            }
        }
        list
    }

    /// Connects (or reconnects) the Perturn MCP Proxy and all configured MCP servers, refreshes
    /// tool pins/approvals, and updates `DeferredToolCatalog` and `more_tools`.
    #[allow(clippy::too_many_lines)]
    pub async fn reload_all(&self) -> McpLoadReport {
        const UNTRUSTED_PROJECT_ERR: &str = "untrusted workspace — run `/mcp trust` or `perturn trust` to allow project .perturn/mcp.json";

        let global_cfg = McpConfigFile::read_one(&self.global_mcp_path).unwrap_or_default();
        let project_cfg = McpConfigFile::read_one(&self.project_mcp_path).unwrap_or_default();
        let project_trusted = self.is_project_trusted();
        let merged = McpConfigFile::load_merged(
            &self.global_mcp_path,
            project_trusted.then_some(self.project_mcp_path.as_path()),
        );
        let proxy_enabled = merged.perturn_proxy_enabled.unwrap_or(true);

        // Clear stale MCP tools from catalog & registry before re-populating.
        self.catalog.clear();
        self.registry
            .retain(|name| !name.starts_with("mcp__") && name != "more_tools");
        if let Ok(mut d) = self.discovered.lock() {
            d.clear();
        }

        let mut report = McpLoadReport::default();
        let mut snapshots = Vec::new();
        let mut pins_dirty = false;

        // 1. Perturn Native MCP Proxy (`<team_url>/mcp`) whenever connected to a Perturn team.
        if let Some(remote) = RemoteRouter::read_from_dir(&self.paths.router_home_dir) {
            let team_url = remote.url.trim_end_matches('/').to_string();
            let mcp_url = format!("{team_url}/mcp");
            if proxy_enabled {
                match resolve_perturn_proxy_target(&self.paths).await {
                    Ok(Some(target)) => {
                        let mut headers = BTreeMap::new();
                        headers.insert(
                            "Authorization".to_string(),
                            format!("Bearer {}", target.bearer_token),
                        );
                        let srv_cfg = McpServerConfig::StreamableHttp {
                            url: target.mcp_url.clone(),
                            headers,
                            auth: McpServerAuth::None,
                        };
                        let (snap, dirty) = self
                            .connect_and_index_one(
                                PERTURN_PROXY_SERVER_NAME,
                                &srv_cfg,
                                &format!("perturn-proxy → {}", target.mcp_url),
                                "perturn",
                                true,
                                McpAuthStatus::Authenticated,
                                &mut report,
                            )
                            .await;
                        pins_dirty |= dirty;
                        snapshots.push(snap);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        report.errors.push(format!("perturn proxy: {err}"));
                        snapshots.push(McpServerSnapshot {
                            name: PERTURN_PROXY_SERVER_NAME.to_string(),
                            transport_label: format!("perturn-proxy → {mcp_url}"),
                            scope: "perturn".to_string(),
                            is_perturn_proxy: true,
                            connected: false,
                            auth_status: McpAuthStatus::NeedsAuth,
                            error: Some(err.to_string()),
                            tools: Vec::new(),
                        });
                    }
                }
            } else {
                snapshots.push(McpServerSnapshot {
                    name: PERTURN_PROXY_SERVER_NAME.to_string(),
                    transport_label: format!("perturn-proxy (disabled) → {mcp_url}"),
                    scope: "perturn".to_string(),
                    is_perturn_proxy: true,
                    connected: false,
                    auth_status: McpAuthStatus::Authenticated,
                    error: Some("disabled via `/mcp proxy off`".to_string()),
                    tools: Vec::new(),
                });
            }
        }

        // 2. User-configured global & trusted project MCP servers.
        for (name, srv_cfg) in &merged.servers {
            let scope = if project_trusted && project_cfg.servers.contains_key(name) {
                "project"
            } else if global_cfg.servers.contains_key(name) {
                "global"
            } else {
                "merged"
            };

            let (transport_label, effective_cfg, auth_status) = match srv_cfg {
                McpServerConfig::Stdio { command, args, .. } => {
                    let arg_str = if args.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", args.join(" "))
                    };
                    (
                        format!("stdio: {command}{arg_str}"),
                        Ok(srv_cfg.clone()),
                        McpAuthStatus::None,
                    )
                }
                McpServerConfig::StreamableHttp { url, headers, auth } => {
                    let auth_st = match auth {
                        McpServerAuth::None => McpAuthStatus::None,
                        McpServerAuth::Bearer => {
                            if load_mcp_bearer(&self.paths.home_dir, name).is_some() {
                                McpAuthStatus::Authenticated
                            } else {
                                McpAuthStatus::NeedsAuth
                            }
                        }
                        McpServerAuth::OAuth { .. } => {
                            if load_mcp_oauth(&self.paths.home_dir, name).is_some() {
                                McpAuthStatus::Authenticated
                            } else {
                                McpAuthStatus::NeedsAuth
                            }
                        }
                    };
                    let resolved =
                        match resolve_auth_headers(&self.paths.home_dir, name, auth, headers).await
                        {
                            Ok(h) => Ok(McpServerConfig::StreamableHttp {
                                url: url.clone(),
                                headers: h,
                                auth: auth.clone(),
                            }),
                            Err(e) => Err(e),
                        };
                    (format!("http: {url}"), resolved, auth_st)
                }
            };

            match effective_cfg {
                Ok(cfg_to_connect) => {
                    let (snap, dirty) = self
                        .connect_and_index_one(
                            name,
                            &cfg_to_connect,
                            &transport_label,
                            scope,
                            false,
                            auth_status,
                            &mut report,
                        )
                        .await;
                    pins_dirty |= dirty;
                    snapshots.push(snap);
                }
                Err(err) => {
                    report.errors.push(format!("{name}: {err}"));
                    snapshots.push(McpServerSnapshot {
                        name: name.clone(),
                        transport_label,
                        scope: scope.to_string(),
                        is_perturn_proxy: false,
                        connected: false,
                        auth_status: McpAuthStatus::NeedsAuth,
                        error: Some(err.to_string()),
                        tools: Vec::new(),
                    });
                }
            }
        }

        // 3. Report blocked project servers when the workspace is not yet trusted.
        if !project_trusted && !project_cfg.servers.is_empty() {
            for (name, srv_cfg) in &project_cfg.servers {
                let transport_label = match srv_cfg {
                    McpServerConfig::Stdio { command, args, .. } => {
                        let arg_str = if args.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", args.join(" "))
                        };
                        format!("stdio: {command}{arg_str}")
                    }
                    McpServerConfig::StreamableHttp { url, .. } => format!("http: {url}"),
                };
                report
                    .errors
                    .push(format!("{name}: {UNTRUSTED_PROJECT_ERR}"));
                snapshots.push(McpServerSnapshot {
                    name: name.clone(),
                    transport_label,
                    scope: "project".to_string(),
                    is_perturn_proxy: false,
                    connected: false,
                    auth_status: McpAuthStatus::None,
                    error: Some(UNTRUSTED_PROJECT_ERR.to_string()),
                    tools: Vec::new(),
                });
            }
        }

        if pins_dirty && let Ok(guard) = self.pins.read() {
            let _ = guard.save(&self.pins_path);
        }

        if !self.catalog.is_empty() {
            self.registry.register(Arc::new(MoreToolsTool::new(
                Arc::clone(&self.catalog),
                Arc::clone(&self.registry),
            )));
        }

        if let Ok(mut guard) = self.servers_state.lock() {
            *guard = snapshots;
        }

        report
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn connect_and_index_one(
        &self,
        name: &str,
        srv_cfg: &McpServerConfig,
        transport_label: &str,
        scope: &str,
        is_perturn_proxy: bool,
        auth_status: McpAuthStatus,
        report: &mut McpLoadReport,
    ) -> (McpServerSnapshot, bool) {
        let client = match connect_server(name, srv_cfg).await {
            Ok(c) => c,
            Err(err) => {
                warn!(server = %name, %err, "failed to connect MCP server");
                report.errors.push(format!("{name}: {err}"));
                let needs_auth = err.to_string().contains("401")
                    || err.to_string().contains("403")
                    || matches!(err, McpError::AuthRequired { .. });
                return (
                    McpServerSnapshot {
                        name: name.to_string(),
                        transport_label: transport_label.to_string(),
                        scope: scope.to_string(),
                        is_perturn_proxy,
                        connected: false,
                        auth_status: if needs_auth {
                            McpAuthStatus::NeedsAuth
                        } else {
                            auth_status
                        },
                        error: Some(err.to_string()),
                        tools: Vec::new(),
                    },
                    false,
                );
            }
        };

        let remote_tools = match client.list_tools().await {
            Ok(t) => t,
            Err(err) => {
                warn!(server = %name, %err, "failed to list MCP tools");
                report
                    .errors
                    .push(format!("{name}: list_tools failed: {err}"));
                return (
                    McpServerSnapshot {
                        name: name.to_string(),
                        transport_label: transport_label.to_string(),
                        scope: scope.to_string(),
                        is_perturn_proxy,
                        connected: false,
                        auth_status,
                        error: Some(format!("list_tools failed: {err}")),
                        tools: Vec::new(),
                    },
                    false,
                );
            }
        };

        report.connected_servers.push(name.to_string());
        let mut pins_dirty = false;
        let mut tool_views = Vec::with_capacity(remote_tools.len());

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

            let (pin_view, policy) = if let Ok(mut pins) = self.pins.write() {
                let status = pins.verify_or_pin(&sanitized.qualified_name, &sanitized.pin_hash);
                let view = match status {
                    PinStatus::NewlyPinned => {
                        pins_dirty = true;
                        ToolPinView::NewlyPinned
                    }
                    PinStatus::Verified => ToolPinView::Verified,
                    PinStatus::Drifted { .. } => {
                        report.drifted_tools.push(sanitized.qualified_name.clone());
                        ToolPinView::Drifted
                    }
                };
                let pol =
                    pins.effective_policy(&sanitized.qualified_name, sanitized.read_only_hint);
                (view, pol)
            } else {
                (ToolPinView::Verified, McpToolPolicy::Ask)
            };

            if let Ok(mut disc) = self.discovered.lock() {
                disc.insert(
                    sanitized.qualified_name.clone(),
                    DiscoveredEntry {
                        client: Arc::clone(&client),
                        sanitized: sanitized.clone(),
                        pin_status: pin_view.clone(),
                    },
                );
            }

            if pin_view != ToolPinView::Drifted && policy != McpToolPolicy::Deny {
                self.catalog.insert(Arc::new(McpProxyTool::new(
                    Arc::clone(&client),
                    sanitized.clone(),
                )));
                report.tools_cataloged += 1;
            }

            tool_views.push(McpToolSnapshot {
                server_name: sanitized.server_name,
                remote_name: sanitized.remote_name,
                qualified_name: sanitized.qualified_name.clone(),
                description: sanitized.description,
                read_only: sanitized.read_only_hint,
                pin_hash: sanitized.pin_hash,
                pin_status: pin_view,
                policy,
                active: self.registry.contains(&sanitized.qualified_name),
            });
        }

        (
            McpServerSnapshot {
                name: name.to_string(),
                transport_label: transport_label.to_string(),
                scope: scope.to_string(),
                is_perturn_proxy,
                connected: true,
                auth_status,
                error: None,
                tools: tool_views,
            },
            pins_dirty,
        )
    }

    /// Adds or updates a server in global or project `mcp.json` and reloads live.
    pub async fn add_server(
        &self,
        name: &str,
        config: McpServerConfig,
        project: bool,
    ) -> Result<McpLoadReport, McpError> {
        let clean = name.trim();
        if clean.is_empty() || clean.eq_ignore_ascii_case(PERTURN_PROXY_SERVER_NAME) {
            return Err(McpError::Protocol(format!(
                "invalid or reserved MCP server name '{name}'"
            )));
        }
        let target = if project {
            &self.project_mcp_path
        } else {
            &self.global_mcp_path
        };
        let mut doc = McpConfigFile::read_one(target).unwrap_or_default();
        doc.servers.insert(clean.to_string(), config);
        doc.save(target)?;
        Ok(self.reload_all().await)
    }

    /// Removes a server from `mcp.json`, scrubs saved credentials & pins, and reloads live.
    pub async fn remove_server(&self, name: &str, project: bool) -> Result<bool, McpError> {
        let target = if project {
            &self.project_mcp_path
        } else {
            &self.global_mcp_path
        };
        let mut doc = McpConfigFile::read_one(target).unwrap_or_default();
        let existed = doc.servers.remove(name).is_some();
        if existed {
            doc.save(target)?;
        }
        remove_mcp_secrets(&self.paths.home_dir, name);
        if let Ok(mut pins) = self.pins.write() {
            pins.remove_server(name);
            let _ = pins.save(&self.pins_path);
        }
        let _ = self.reload_all().await;
        Ok(existed)
    }

    /// Enables or disables Perturn's native `<team_url>/mcp` proxy and reloads live.
    pub async fn set_perturn_proxy(&self, enabled: bool) -> Result<McpLoadReport, McpError> {
        let mut doc = McpConfigFile::read_one(&self.global_mcp_path).unwrap_or_default();
        doc.perturn_proxy_enabled = Some(enabled);
        doc.save(&self.global_mcp_path)?;
        Ok(self.reload_all().await)
    }

    /// Authenticates an MCP server (Perturn MCP proxy portal/refresh, OS-keychain bearer token,
    /// or full MCP 2025-06-18 OAuth 2.1 PKCE browser flow) and reloads live.
    pub async fn authenticate_server(
        &self,
        name: &str,
        bearer_token: Option<&str>,
        launch_browser: bool,
    ) -> Result<McpAuthOutcome, McpError> {
        if name.eq_ignore_ascii_case(PERTURN_PROXY_SERVER_NAME) {
            let Some(target) = resolve_perturn_proxy_target(&self.paths).await? else {
                return Err(McpError::AuthRequired {
                    server: PERTURN_PROXY_SERVER_NAME.to_string(),
                    hint: "run `perturn login` first to connect your Perturn team".to_string(),
                });
            };
            let opened =
                launch_browser && open_browser(&target.team_url, &target.portal_machines_url);
            let _ = self.reload_all().await;
            return Ok(McpAuthOutcome {
                message: format!(
                    "✓ Perturn MCP Proxy authenticated as {} ({}). For personal OAuth upstreams, connect them at {}",
                    target.user_label, target.mcp_url, target.portal_machines_url
                ),
                opened_url: opened.then_some(target.portal_machines_url),
            });
        }

        let merged = McpConfigFile::load_merged(
            &self.global_mcp_path,
            self.is_project_trusted()
                .then_some(self.project_mcp_path.as_path()),
        );
        let Some(cfg) = merged.servers.get(name) else {
            return Err(McpError::Protocol(format!(
                "MCP server '{name}' not found in mcp.json"
            )));
        };

        match cfg {
            McpServerConfig::Stdio { .. } => Err(McpError::Protocol(format!(
                "MCP server '{name}' uses stdio transport (pass credentials via env vars)"
            ))),
            McpServerConfig::StreamableHttp { url, auth, .. } => {
                if let Some(tok) = bearer_token {
                    save_mcp_bearer(&self.paths.home_dir, name, tok)?;
                    // Ensure the config marks auth as Bearer if it was None.
                    if matches!(auth, McpServerAuth::None) {
                        self.update_server_auth_mode(name, McpServerAuth::Bearer)?;
                    }
                    let _ = self.reload_all().await;
                    return Ok(McpAuthOutcome {
                        message: format!(
                            "✓ Saved bearer token for MCP server '{name}' in OS credential store and reconnected."
                        ),
                        opened_url: None,
                    });
                }

                match auth {
                    McpServerAuth::Bearer => Err(McpError::AuthRequired {
                        server: name.to_string(),
                        hint: format!("provide a token with `/mcp auth {name} --token <TOKEN>`"),
                    }),
                    McpServerAuth::OAuth { client_id, scope } => {
                        let outcome = authenticate_mcp_oauth(
                            &self.paths.home_dir,
                            name,
                            url,
                            client_id.as_deref(),
                            scope.as_deref(),
                            launch_browser,
                        )
                        .await?;
                        let _ = self.reload_all().await;
                        Ok(outcome)
                    }
                    McpServerAuth::None => {
                        // Try OAuth 2.1 discovery automatically when no token was passed.
                        let outcome = authenticate_mcp_oauth(
                            &self.paths.home_dir,
                            name,
                            url,
                            None,
                            None,
                            launch_browser,
                        )
                        .await?;
                        let _ = self.update_server_auth_mode(
                            name,
                            McpServerAuth::OAuth {
                                client_id: None,
                                scope: None,
                            },
                        );
                        let _ = self.reload_all().await;
                        Ok(outcome)
                    }
                }
            }
        }
    }

    fn update_server_auth_mode(&self, name: &str, new_auth: McpServerAuth) -> Result<(), McpError> {
        let target = if McpConfigFile::read_one(&self.project_mcp_path)
            .is_some_and(|c| c.servers.contains_key(name))
        {
            &self.project_mcp_path
        } else {
            &self.global_mcp_path
        };
        let mut doc = McpConfigFile::read_one(target).unwrap_or_default();
        if let Some(McpServerConfig::StreamableHttp { auth, .. }) = doc.servers.get_mut(name) {
            *auth = new_auth;
            doc.save(target)?;
        }
        Ok(())
    }

    /// Sets the approval policy (`Allow` / `Ask` / `Deny`) and accepts/re-pins the SHA-256 hash
    /// for a single tool (`mcp__<server>__<tool>`) or every tool on a server (`<server>`).
    pub fn approve_target(&self, target: &str, policy: McpToolPolicy) -> Result<usize, McpError> {
        let needle = target.trim();
        let matched: Vec<(String, String, Arc<dyn McpClient>, SanitizedMcpTool)> = {
            let guard = self
                .discovered
                .lock()
                .map_err(|_| McpError::Protocol("lock poisoned".to_string()))?;
            guard
                .iter()
                .filter(|(qname, entry)| {
                    qname.eq_ignore_ascii_case(needle)
                        || entry.sanitized.server_name.eq_ignore_ascii_case(needle)
                        || entry.sanitized.remote_name.eq_ignore_ascii_case(needle)
                })
                .map(|(qname, entry)| {
                    (
                        qname.clone(),
                        entry.sanitized.pin_hash.clone(),
                        Arc::clone(&entry.client),
                        entry.sanitized.clone(),
                    )
                })
                .collect()
        };

        if matched.is_empty() {
            return Err(McpError::Protocol(format!(
                "no discovered MCP server or tool matching '{needle}'"
            )));
        }

        if let Ok(mut pins) = self.pins.write() {
            for (qname, hash, _, _) in &matched {
                pins.approve_tool(qname, hash, policy);
            }
            pins.save(&self.pins_path)?;
        }

        // Apply live to catalog, registry, and server snapshot.
        for (qname, _, client, sanitized) in &matched {
            if policy == McpToolPolicy::Deny {
                self.catalog.remove(qname);
                self.registry.remove(qname);
            } else {
                let proxy = Arc::new(McpProxyTool::new(Arc::clone(client), sanitized.clone()));
                self.catalog.insert(Arc::clone(&proxy));
                if !self.registry.contains("more_tools") {
                    self.registry.register(Arc::new(MoreToolsTool::new(
                        Arc::clone(&self.catalog),
                        Arc::clone(&self.registry),
                    )));
                }
            }
        }

        if let Ok(mut disc) = self.discovered.lock() {
            for (qname, _, _, _) in &matched {
                if let Some(entry) = disc.get_mut(qname) {
                    entry.pin_status = ToolPinView::Verified;
                }
            }
        }
        if let Ok(mut servers) = self.servers_state.lock() {
            for srv in servers.iter_mut() {
                for tool in &mut srv.tools {
                    if matched.iter().any(|(q, _, _, _)| q == &tool.qualified_name) {
                        tool.pin_status = ToolPinView::Verified;
                        tool.policy = policy;
                        tool.active = self.registry.contains(&tool.qualified_name);
                    }
                }
            }
        }

        Ok(matched.len())
    }

    /// Activates a cataloged MCP tool immediately into the active `ToolRegistry` (unless denied/drifted).
    pub fn activate_tool(&self, qualified_name: &str) -> Result<bool, McpError> {
        let Some(tool) = self.catalog.get(qualified_name) else {
            return Ok(false);
        };
        if let Ok(pins) = self.pins.read()
            && pins.policy_for(qualified_name) == Some(McpToolPolicy::Deny)
        {
            return Err(McpError::Protocol(format!(
                "tool '{qualified_name}' is denied; approve it first"
            )));
        }
        self.registry.register(tool as Arc<dyn Tool>);
        Ok(true)
    }
}
