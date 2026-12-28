//! Central [`PluginManager`] coordinating plugin discovery (`~/.perturn/plugins/*` and
//! workspace-trust-gated `<workspace>/.perturn/plugins/*`), SHA-256 pin verification and
//! drift quarantine, enable/disable state (`~/.perturn/plugins-state.json`), scoped OS-keychain
//! secrets (`~/.perturn/plugin-secrets/<id>/`), and aggregation of slash commands, subagent
//! personas, prompt rules/skills, themes, MCP servers, command hooks, and RPC plugins.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use perturn_auth::{
    CredentialStoreKind, OsSecretStore, SecretSlot, SecretStore as _, WorkspaceTrustStatus,
    WorkspaceTrustStore, write_private_atomic,
};
use perturn_core::AgentHook;
use perturn_mcp::McpServerConfig;
use perturn_tools::Tool;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::PluginError;
use crate::claude_compat::{
    DiscoveredRuleAsset, DiscoveredSkillAsset, discover_plugin_rules, discover_plugin_skills,
    is_claude_plugin_dir, load_claude_compat_plugin, strip_frontmatter,
};
use crate::hooks::PluginCommandHook;
use crate::manifest::{
    PluginCapabilities, PluginManifest, PluginPinStatus, PluginPinStore, compute_plugin_digest,
    expand_command_prompt, plugin_id_slug, read_contained_non_symlink,
};
use crate::official::{PluginTemplate, install_official_plugin, scaffold_plugin};
use crate::rpc_plugin::RpcPluginClient;

/// Discovery scope of an installed plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginScope {
    User,
    Project,
}

impl PluginScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// On-disk manifest format detected for a plugin directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginFormat {
    PerturnToml,
    ClaudeCompat,
}

impl PluginFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PerturnToml => "perturn-toml",
            Self::ClaudeCompat => "claude-compat",
        }
    }
}

/// Security and lifecycle status of a discovered plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PluginStatus {
    /// Enabled, verified against SHA-256 pin (and workspace-trusted if project-scoped).
    Active,
    /// Explicitly disabled by the user in `~/.perturn/plugins-state.json`.
    Disabled,
    /// Project-scoped plugin blocked because the workspace is not trusted or changed since approval.
    Untrusted,
    /// Plugin directory files changed since last SHA-256 approval — quarantined until re-approved.
    Drifted {
        expected_sha256: String,
        actual_sha256: String,
    },
    /// Manifest failed to parse or failed security validation.
    Invalid { error: String },
}

impl PluginStatus {
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }

    pub const fn label(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::Untrusted => "untrusted",
            Self::Drifted { .. } => "drifted",
            Self::Invalid { .. } => "invalid",
        }
    }
}

/// Persisted enable/disable plugin flags (`~/.perturn/plugins-state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginStateStore {
    #[serde(default)]
    pub enabled: BTreeMap<String, bool>,
}

impl PluginStateStore {
    pub fn store_path(home_dir: &Path) -> PathBuf {
        home_dir.join("plugins-state.json")
    }

    pub fn load(home_dir: &Path) -> Self {
        let path = Self::store_path(home_dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, home_dir: &Path) -> Result<(), PluginError> {
        let path = Self::store_path(home_dir);
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| PluginError::Io(format!("serialize plugins-state.json: {e}")))?;
        write_private_atomic(&path, &format!("{body}\n")).map_err(PluginError::Io)
    }

    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        self.enabled.get(plugin_id).copied().unwrap_or(true)
    }

    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) {
        self.enabled.insert(plugin_id.to_string(), enabled);
    }

    pub fn remove(&mut self, plugin_id: &str) -> bool {
        self.enabled.remove(plugin_id).is_some()
    }
}

/// Aggregated slash command contributed by an active plugin (ready to merge into TUI `/` commands).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSlashCommand {
    pub plugin_id: String,
    pub name: String,
    pub description: String,
    pub prompt_template: String,
}

impl PluginSlashCommand {
    /// Expands `$ARGUMENTS` with the user's invocation arguments.
    pub fn render_prompt(&self, arguments: &str) -> String {
        expand_command_prompt(&self.prompt_template, arguments)
    }
}

/// Aggregated named subagent persona contributed by an active plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAgentDef {
    pub plugin_id: String,
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub tools: Vec<String>,
    pub read_only: bool,
    pub model: Option<String>,
}

/// Aggregated TOML theme override contributed by an active plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginThemeDef {
    pub plugin_id: String,
    pub name: String,
    pub path: PathBuf,
    pub raw_toml: String,
}

/// Alias returned by plugin installation routines (including [`PluginManager::install_from_git`]).
pub type PluginInstallOutcome = PluginSnapshot;

/// Parsed and security-validated remote Git plugin source (`github:<owner>/<repo>[@ref]` or `https://<host>/<path>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginSource {
    /// Canonical HTTPS clone URL (strictly `https://`).
    pub clone_url: String,
    /// Optional validated branch or tag reference passed to `git clone --branch <ref>`.
    pub git_ref: Option<String>,
    /// Human-readable source specifier.
    pub display_source: String,
}

/// Parses and strictly validates a remote plugin source specifier.
///
/// Supported remote formats:
/// - `github:<owner>/<repo>`
/// - `github:<owner>/<repo>@<git_ref>`
/// - `https://github.com/<owner>/<repo>[.git]`
/// - `https://<host>/<path>`
///
/// Returns `Ok(None)` for local filesystem paths, `Ok(Some(RemotePluginSource))` for valid
/// HTTPS/GitHub sources, and `Err(PluginError::InvalidManifest)` for disallowed schemes
/// (`http://`, `file://`, `ssh://`, `git://`), flag injection (leading `-`), path traversal
/// (`..`), whitespace, control characters, or malformed refs.
pub fn parse_remote_plugin_source(spec: &str) -> Result<Option<RemotePluginSource>, PluginError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('-') {
        return Err(PluginError::InvalidManifest(
            "plugin source must not start with '-' (flag injection rejected)".to_string(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(PluginError::InvalidManifest(
            "plugin source must not contain control characters".to_string(),
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    for bad_prefix in [
        "http://", "file://", "ssh://", "git://", "ftp://", "ftps://", "git@",
    ] {
        if lower.starts_with(bad_prefix) {
            return Err(PluginError::InvalidManifest(format!(
                "disallowed remote plugin scheme '{bad_prefix}'; only https:// or github:<owner>/<repo>[@ref] is allowed"
            )));
        }
    }

    if let Some(rest) = strip_ascii_prefix(trimmed, "github:") {
        return parse_github_shorthand(rest).map(Some);
    }

    if let Some(rest) = strip_ascii_prefix(trimmed, "https://") {
        return parse_https_git_url(rest).map(Some);
    }

    // Reject any other explicit URL scheme (`<scheme>://`), while allowing Windows drive paths (`C:\...`).
    if let Some(idx) = trimmed.find("://") {
        let scheme = &trimmed[..idx];
        return Err(PluginError::InvalidManifest(format!(
            "unsupported remote plugin URL scheme '{scheme}://'; only https:// or github:<owner>/<repo>[@ref] is allowed"
        )));
    }

    Ok(None)
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix_lower: &str) -> Option<&'a str> {
    if s.len() >= prefix_lower.len() && s[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower) {
        Some(&s[prefix_lower.len()..])
    } else {
        None
    }
}

fn parse_github_shorthand(rest: &str) -> Result<RemotePluginSource, PluginError> {
    if rest.is_empty()
        || rest.chars().any(|c| c.is_whitespace() || c.is_control())
        || rest.contains("..")
        || rest.contains('\\')
        || rest.contains('?')
        || rest.contains('#')
    {
        return Err(PluginError::InvalidManifest(format!(
            "invalid GitHub plugin specifier 'github:{rest}'"
        )));
    }

    let (repo_part, git_ref) = match rest.split_once('@') {
        Some((r, ref_str)) => {
            validate_git_ref(ref_str)?;
            (r, Some(ref_str.to_string()))
        }
        None => (rest, None),
    };

    let mut segments = repo_part.split('/');
    let owner = segments.next().unwrap_or("");
    let raw_repo = segments.next().unwrap_or("");
    if segments.next().is_some() {
        return Err(PluginError::InvalidManifest(format!(
            "GitHub plugin specifier must be github:<owner>/<repo>[@ref], got 'github:{rest}'"
        )));
    }
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);

    validate_repo_segment(owner, "GitHub owner")?;
    validate_repo_segment(repo, "GitHub repository")?;

    let display_source = match &git_ref {
        Some(r) => format!("github:{owner}/{repo}@{r}"),
        None => format!("github:{owner}/{repo}"),
    };
    Ok(RemotePluginSource {
        clone_url: format!("https://github.com/{owner}/{repo}.git"),
        git_ref,
        display_source,
    })
}

fn parse_https_git_url(rest: &str) -> Result<RemotePluginSource, PluginError> {
    if rest.is_empty()
        || rest.chars().any(|c| c.is_whitespace() || c.is_control())
        || rest.contains("..")
        || rest.contains('\\')
        || rest.contains('?')
        || rest.contains('#')
    {
        return Err(PluginError::InvalidManifest(format!(
            "invalid HTTPS plugin URL 'https://{rest}'"
        )));
    }

    let Some((authority, raw_path)) = rest.split_once('/') else {
        return Err(PluginError::InvalidManifest(format!(
            "HTTPS plugin URL must include a repository path: 'https://{rest}'"
        )));
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(PluginError::InvalidManifest(
            "HTTPS plugin URL must not embed credentials or have an empty host".to_string(),
        ));
    }
    validate_https_authority(authority)?;

    let clean_path = raw_path.trim_end_matches('/');
    if clean_path.is_empty() {
        return Err(PluginError::InvalidManifest(
            "HTTPS plugin URL must include a repository path".to_string(),
        ));
    }

    let segments: Vec<&str> = clean_path.split('/').collect();
    let host_only = authority.split(':').next().unwrap_or(authority);
    if host_only.eq_ignore_ascii_case("github.com") && segments.len() < 2 {
        return Err(PluginError::InvalidManifest(
            "GitHub HTTPS URL must include <owner>/<repo>".to_string(),
        ));
    }
    for seg in &segments {
        validate_repo_segment(seg, "URL path segment")?;
    }

    let clone_url = format!("https://{authority}/{clean_path}");
    Ok(RemotePluginSource {
        display_source: clone_url.clone(),
        clone_url,
        git_ref: None,
    })
}

fn validate_https_authority(authority: &str) -> Result<(), PluginError> {
    let (host, port_opt) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host.is_empty()
        || host.starts_with('-')
        || host.starts_with('.')
        || host.ends_with('.')
        || !host.contains('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(PluginError::InvalidManifest(format!(
            "invalid HTTPS plugin host '{host}'"
        )));
    }
    if let Some(port) = port_opt {
        let parsed = port
            .parse::<u16>()
            .map_err(|_| PluginError::InvalidManifest(format!("invalid HTTPS port '{port}'")))?;
        if parsed == 0 {
            return Err(PluginError::InvalidManifest(
                "HTTPS port must be non-zero".to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_repo_segment(seg: &str, label: &str) -> Result<(), PluginError> {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.contains("..")
        || seg.starts_with('-')
        || seg.starts_with('.')
        || !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(PluginError::InvalidManifest(format!(
            "invalid {label} '{seg}'"
        )));
    }
    Ok(())
}

fn validate_git_ref(git_ref: &str) -> Result<(), PluginError> {
    if git_ref.is_empty()
        || git_ref.len() > 128
        || git_ref.starts_with('-')
        || git_ref.starts_with('/')
        || git_ref.starts_with('.')
        || git_ref.ends_with('/')
        || git_ref.ends_with('.')
        || Path::new(git_ref)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        || git_ref.contains("..")
        || git_ref.contains("//")
        || git_ref.contains("@{")
        || !git_ref
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        return Err(PluginError::InvalidManifest(format!(
            "invalid git ref '{git_ref}'"
        )));
    }
    Ok(())
}

/// Read-only UI/CLI snapshot of one discovered plugin (for `/plugins` modal & `perturn plugin list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSnapshot {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub scope: PluginScope,
    pub format: PluginFormat,
    pub status: PluginStatus,
    pub enabled: bool,
    pub digest_sha256: Option<String>,
    pub path: PathBuf,
    pub command_names: Vec<String>,
    pub agent_names: Vec<String>,
    pub hook_count: usize,
    pub mcp_server_names: Vec<String>,
    pub has_rpc_plugin: bool,
    pub theme_names: Vec<String>,
    pub required_secrets: Vec<String>,
    pub configured_secrets: Vec<String>,
    pub capabilities: PluginCapabilities,
}

struct LoadedPlugin {
    id: String,
    pin_key: String,
    scope: PluginScope,
    format: PluginFormat,
    status: PluginStatus,
    enabled: bool,
    digest_sha256: Option<String>,
    dir: PathBuf,
    manifest: Option<PluginManifest>,
    rules: Vec<DiscoveredRuleAsset>,
    skills: Vec<DiscoveredSkillAsset>,
    secrets: BTreeMap<String, String>,
}

/// Central runtime manager for Perturn plugins.
pub struct PluginManager {
    home_dir: PathBuf,
    workspace: PathBuf,
    loaded: Vec<LoadedPlugin>,
    pin_store: PluginPinStore,
    state_store: PluginStateStore,
    workspace_trust: WorkspaceTrustStatus,
    rpc_clients: Vec<Arc<RpcPluginClient>>,
}

impl PluginManager {
    /// Discovers, validates, trust-gates, and pin-checks all user and project plugins.
    pub fn load(home_dir: PathBuf, workspace: PathBuf) -> Self {
        let mut mgr = Self {
            home_dir,
            workspace,
            loaded: Vec::new(),
            pin_store: PluginPinStore::default(),
            state_store: PluginStateStore::default(),
            workspace_trust: WorkspaceTrustStatus::NoLocalConfig,
            rpc_clients: Vec::new(),
        };
        mgr.reload();
        mgr
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn user_plugins_dir(&self) -> PathBuf {
        self.home_dir.join("plugins")
    }

    pub fn project_plugins_dir(&self) -> PathBuf {
        self.workspace.join(".perturn").join("plugins")
    }

    pub fn workspace_trust_status(&self) -> &WorkspaceTrustStatus {
        &self.workspace_trust
    }

    /// Re-scans `~/.perturn/plugins/*` and `<workspace>/.perturn/plugins/*`, re-evaluates
    /// [`WorkspaceTrustStore`], verifies SHA-256 pins, and refreshes all cached plugin metadata.
    pub fn reload(&mut self) {
        self.loaded.clear();
        self.rpc_clients.clear();

        self.pin_store = PluginPinStore::load(&self.home_dir);
        self.state_store = PluginStateStore::load(&self.home_dir);
        let trust_store = WorkspaceTrustStore::load(&self.home_dir);
        self.workspace_trust = trust_store.check(&self.workspace);

        let mut pins_dirty = false;

        let user_dir = self.user_plugins_dir();
        for dir in list_plugin_subdirs(&user_dir) {
            let entry = self.load_single_plugin(&dir, PluginScope::User, true, &mut pins_dirty);
            self.loaded.push(entry);
        }

        let project_trusted = self.workspace_trust == WorkspaceTrustStatus::Trusted;
        let project_dir = self.project_plugins_dir();
        for dir in list_plugin_subdirs(&project_dir) {
            let entry = self.load_single_plugin(
                &dir,
                PluginScope::Project,
                project_trusted,
                &mut pins_dirty,
            );
            self.loaded.push(entry);
        }

        if pins_dirty && let Err(err) = self.pin_store.save(&self.home_dir) {
            warn!(%err, "failed to persist plugin-pins.json");
        }
    }

    fn load_single_plugin(
        &mut self,
        dir: &Path,
        scope: PluginScope,
        workspace_trusted: bool,
        pins_dirty: &mut bool,
    ) -> LoadedPlugin {
        let fallback_id = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        let (format, parsed) = parse_plugin_dir(dir);
        let (manifest, rules, skills) = match parsed {
            Ok(tuple) => tuple,
            Err(err) => {
                return LoadedPlugin {
                    pin_key: pin_key_for(scope, &fallback_id),
                    id: fallback_id,
                    scope,
                    format,
                    status: PluginStatus::Invalid {
                        error: err.to_string(),
                    },
                    enabled: false,
                    digest_sha256: None,
                    dir: dir.to_path_buf(),
                    manifest: None,
                    rules: Vec::new(),
                    skills: Vec::new(),
                    secrets: BTreeMap::new(),
                };
            }
        };

        let id = manifest.plugin.id.clone();
        let pin_key = pin_key_for(scope, &id);
        let enabled = self.state_store.is_enabled(&id);
        let digest = compute_plugin_digest(dir).ok();
        let status = self.evaluate_plugin_status(
            scope,
            workspace_trusted,
            &pin_key,
            digest.as_deref(),
            enabled,
            pins_dirty,
        );

        let mut secrets = BTreeMap::new();
        if status.is_active() {
            for secret_name in &manifest.capabilities.secrets {
                if let Some(val) = self.load_secret(&id, secret_name) {
                    secrets.insert(secret_name.clone(), val);
                }
            }
        }

        LoadedPlugin {
            id,
            pin_key,
            scope,
            format,
            status,
            enabled,
            digest_sha256: digest,
            dir: dir.to_path_buf(),
            manifest: Some(manifest),
            rules,
            skills,
            secrets,
        }
    }

    fn evaluate_plugin_status(
        &mut self,
        scope: PluginScope,
        workspace_trusted: bool,
        pin_key: &str,
        digest: Option<&str>,
        enabled: bool,
        pins_dirty: &mut bool,
    ) -> PluginStatus {
        // STRICT Workspace Trust Gate: project-scoped plugins in untrusted or changed workspaces
        // are NEVER activated and NEVER execute hooks, MCP servers, or RPC processes.
        if scope == PluginScope::Project && !workspace_trusted {
            return PluginStatus::Untrusted;
        }
        let Some(actual) = digest else {
            return PluginStatus::Invalid {
                error: "failed to compute plugin SHA-256 digest".to_string(),
            };
        };
        match self.pin_store.verify_or_pin(pin_key, actual) {
            PluginPinStatus::NewlyPinned => {
                *pins_dirty = true;
                if enabled {
                    PluginStatus::Active
                } else {
                    PluginStatus::Disabled
                }
            }
            PluginPinStatus::Verified => {
                if enabled {
                    PluginStatus::Active
                } else {
                    PluginStatus::Disabled
                }
            }
            PluginPinStatus::Drifted { expected, actual } => PluginStatus::Drifted {
                expected_sha256: expected,
                actual_sha256: actual,
            },
        }
    }

    /// Starts long-lived `[rpc_plugin]` processes for all `Active` plugins that declare one.
    /// Returns `(discovered_tools, error_messages)`.
    pub async fn start_rpc_plugins(&mut self) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
        self.rpc_clients.clear();
        let mut tools = Vec::new();
        let mut errors = Vec::new();

        for plugin in &self.loaded {
            if !plugin.status.is_active() {
                continue;
            }
            let Some(ref manifest) = plugin.manifest else {
                continue;
            };
            let Some(ref rpc_spec) = manifest.rpc_plugin else {
                continue;
            };
            match RpcPluginClient::start(
                &plugin.id,
                &plugin.dir,
                &self.workspace,
                rpc_spec,
                &plugin.secrets,
            )
            .await
            {
                Ok(client) => {
                    tools.extend(client.tools());
                    self.rpc_clients.push(client);
                }
                Err(err) => {
                    warn!(plugin = %plugin.id, %err, "failed to start rpc plugin");
                    errors.push(format!("{}: {err}", plugin.id));
                }
            }
        }
        (tools, errors)
    }

    /// Returns all tools exposed by started RPC plugins.
    pub fn rpc_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.rpc_clients
            .iter()
            .flat_map(RpcPluginClient::tools)
            .collect()
    }

    /// Aggregates slash commands from all `Active` plugins (ready to merge into TUI `/` commands).
    pub fn commands(&self) -> Vec<PluginSlashCommand> {
        let mut by_name: BTreeMap<String, PluginSlashCommand> = BTreeMap::new();
        for plugin in self.active_plugins() {
            let Some(ref manifest) = plugin.manifest else {
                continue;
            };
            for cmd in &manifest.commands {
                let prompt_path = plugin.dir.join(&cmd.prompt_file);
                let Ok(raw) = read_contained_non_symlink(&plugin.dir, &prompt_path) else {
                    warn!(
                        plugin = %plugin.id,
                        file = %prompt_path.display(),
                        "skipping command with unreadable or symlinked prompt_file"
                    );
                    continue;
                };
                let (_, body) = strip_frontmatter(&raw);
                by_name.insert(
                    cmd.name.clone(),
                    PluginSlashCommand {
                        plugin_id: plugin.id.clone(),
                        name: cmd.name.clone(),
                        description: cmd.description.clone(),
                        prompt_template: body.trim().to_string(),
                    },
                );
            }
        }
        by_name.into_values().collect()
    }

    /// Aggregates named subagent personas from all `Active` plugins.
    pub fn agents(&self) -> Vec<PluginAgentDef> {
        let mut by_name: BTreeMap<String, PluginAgentDef> = BTreeMap::new();
        for plugin in self.active_plugins() {
            let Some(ref manifest) = plugin.manifest else {
                continue;
            };
            for agent in &manifest.agents {
                let prompt_path = plugin.dir.join(&agent.prompt_file);
                let Ok(raw) = read_contained_non_symlink(&plugin.dir, &prompt_path) else {
                    warn!(
                        plugin = %plugin.id,
                        file = %prompt_path.display(),
                        "skipping agent with unreadable or symlinked prompt_file"
                    );
                    continue;
                };
                let (_, body) = strip_frontmatter(&raw);
                by_name.insert(
                    agent.name.clone(),
                    PluginAgentDef {
                        plugin_id: plugin.id.clone(),
                        name: agent.name.clone(),
                        description: agent.description.clone(),
                        system_prompt: body.trim().to_string(),
                        tools: agent.tools.clone(),
                        read_only: agent.read_only,
                        model: agent.model.clone(),
                    },
                );
            }
        }
        by_name.into_values().collect()
    }

    /// Aggregates TOML theme overrides from all `Active` plugins.
    pub fn themes(&self) -> Vec<PluginThemeDef> {
        let mut out = Vec::new();
        for plugin in self.active_plugins() {
            let Some(ref manifest) = plugin.manifest else {
                continue;
            };
            for theme in &manifest.themes {
                let path = plugin.dir.join(&theme.file);
                let Ok(raw_toml) = read_contained_non_symlink(&plugin.dir, &path) else {
                    continue;
                };
                out.push(PluginThemeDef {
                    plugin_id: plugin.id.clone(),
                    name: theme.name.clone(),
                    path,
                    raw_toml,
                });
            }
        }
        out
    }

    /// Renders active plugin rules and skill index for injection into the system prompt.
    pub fn prompt_rules_section(&self) -> String {
        let mut out = String::new();
        let mut skills_lines = Vec::new();

        for plugin in self.active_plugins() {
            for rule in &plugin.rules {
                let _ = write!(out, "\n\n## Plugin Rules ({})\n{}", rule.label, rule.body);
            }
            for skill in &plugin.skills {
                skills_lines.push(format!(
                    "- **{}** (plugin `{}`): {} (read `{}`)",
                    skill.name,
                    plugin.id,
                    skill.description,
                    skill.path.display()
                ));
            }
        }

        if !skills_lines.is_empty() {
            out.push_str("\n\n## Plugin Skills\n");
            for line in skills_lines {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
    }

    /// Aggregates bundled MCP server configs from all `Active` plugins (with scoped secrets).
    pub fn mcp_servers(&self) -> BTreeMap<String, McpServerConfig> {
        let mut servers = BTreeMap::new();
        for plugin in self.active_plugins() {
            let Some(ref manifest) = plugin.manifest else {
                continue;
            };
            for srv in &manifest.mcp_servers {
                let Ok(cfg) = srv.to_mcp_server_config(&plugin.dir, &plugin.secrets) else {
                    continue;
                };
                let key = if servers.contains_key(&srv.name) {
                    format!("{}_{}", plugin_id_slug(&plugin.id), srv.name)
                } else {
                    srv.name.clone()
                };
                servers.insert(key, cfg);
            }
        }
        servers
    }

    /// Aggregates executable lifecycle hooks (`PluginCommandHook` + started `RpcPluginHook`s)
    /// from all `Active` plugins, ready to register on `perturn_core::AgentSession`.
    pub fn hooks(&self) -> Vec<Arc<dyn AgentHook>> {
        let mut out: Vec<Arc<dyn AgentHook>> = Vec::new();
        for plugin in self.active_plugins() {
            let Some(ref manifest) = plugin.manifest else {
                continue;
            };
            for spec in &manifest.hooks {
                match PluginCommandHook::from_spec(
                    &plugin.id,
                    plugin.dir.clone(),
                    self.workspace.clone(),
                    spec,
                    plugin.secrets.clone(),
                ) {
                    Ok(hook) => out.push(Arc::new(hook)),
                    Err(err) => {
                        warn!(plugin = %plugin.id, %err, "skipping invalid plugin command hook");
                    }
                }
            }
        }
        for client in &self.rpc_clients {
            if let Some(hook) = client.hook() {
                out.push(hook);
            }
        }
        out
    }

    /// Returns a snapshot of all discovered plugins (active, disabled, untrusted, drifted, invalid)
    /// for `/plugins` TUI modal and `perturn plugin list`.
    pub fn snapshot(&self) -> Vec<PluginSnapshot> {
        self.loaded.iter().map(|p| self.build_snapshot(p)).collect()
    }

    fn build_snapshot(&self, p: &LoadedPlugin) -> PluginSnapshot {
        match &p.manifest {
            Some(m) => {
                let configured_secrets = m
                    .capabilities
                    .secrets
                    .iter()
                    .filter(|s| self.load_secret(&p.id, s).is_some())
                    .cloned()
                    .collect();
                PluginSnapshot {
                    id: m.plugin.id.clone(),
                    name: m.plugin.name.clone(),
                    version: m.plugin.version.clone(),
                    description: m.plugin.description.clone(),
                    scope: p.scope,
                    format: p.format,
                    status: p.status.clone(),
                    enabled: p.enabled,
                    digest_sha256: p.digest_sha256.clone(),
                    path: p.dir.clone(),
                    command_names: m.commands.iter().map(|c| c.name.clone()).collect(),
                    agent_names: m.agents.iter().map(|a| a.name.clone()).collect(),
                    hook_count: m.hooks.len(),
                    mcp_server_names: m.mcp_servers.iter().map(|s| s.name.clone()).collect(),
                    has_rpc_plugin: m.rpc_plugin.is_some(),
                    theme_names: m.themes.iter().map(|t| t.name.clone()).collect(),
                    required_secrets: m.capabilities.secrets.clone(),
                    configured_secrets,
                    capabilities: m.capabilities.clone(),
                }
            }
            None => PluginSnapshot {
                id: p.id.clone(),
                name: p.id.clone(),
                version: String::new(),
                description: String::new(),
                scope: p.scope,
                format: p.format,
                status: p.status.clone(),
                enabled: p.enabled,
                digest_sha256: p.digest_sha256.clone(),
                path: p.dir.clone(),
                command_names: Vec::new(),
                agent_names: Vec::new(),
                hook_count: 0,
                mcp_server_names: Vec::new(),
                has_rpc_plugin: false,
                theme_names: Vec::new(),
                required_secrets: Vec::new(),
                configured_secrets: Vec::new(),
                capabilities: PluginCapabilities::default(),
            },
        }
    }

    fn active_plugins(&self) -> impl Iterator<Item = &LoadedPlugin> {
        self.loaded.iter().filter(|p| p.status.is_active())
    }

    /// Installs a plugin from a local directory (`plugin.toml` or Claude Code layout) into user
    /// or project scope, validates it, copies non-symlink files, and reloads.
    pub fn install_from_path(
        &mut self,
        source_dir: &Path,
        project_scope: bool,
    ) -> Result<PluginSnapshot, PluginError> {
        if !source_dir.is_dir() {
            return Err(PluginError::NotFound(format!(
                "source plugin directory not found: {}",
                source_dir.display()
            )));
        }
        let manifest = if source_dir.join("plugin.toml").is_file() {
            PluginManifest::load_from_file(&source_dir.join("plugin.toml"))?
        } else if is_claude_plugin_dir(source_dir) {
            load_claude_compat_plugin(source_dir)?.manifest
        } else {
            return Err(PluginError::InvalidManifest(format!(
                "{} does not contain plugin.toml or plugin.json",
                source_dir.display()
            )));
        };

        let id = manifest.plugin.id;
        let dest_parent = if project_scope {
            self.project_plugins_dir()
        } else {
            self.user_plugins_dir()
        };
        let dest_dir = dest_parent.join(plugin_id_slug(&id));
        if dest_dir.exists() {
            fs::remove_dir_all(&dest_dir)
                .map_err(|e| PluginError::Io(format!("replace existing plugin dir: {e}")))?;
        }
        copy_dir_no_symlinks(source_dir, &dest_dir, 0)?;

        // Record fresh pin for the newly installed plugin (user scope or already-trusted project).
        let scope = if project_scope {
            PluginScope::Project
        } else {
            PluginScope::User
        };
        if let Ok(digest) = compute_plugin_digest(&dest_dir) {
            let key = pin_key_for(scope, &id);
            self.pin_store.approve(&key, &digest);
            let _ = self.pin_store.save(&self.home_dir);
        }

        self.reload();
        self.find_snapshot(&id, Some(scope)).ok_or_else(|| {
            PluginError::NotFound(format!("installed plugin '{id}' failed to reload"))
        })
    }

    /// Installs a plugin from a validated remote HTTPS/GitHub repository via a shallow
    /// `git clone` with a scrubbed environment, validates its manifest (`plugin.toml` or
    /// `.claude-plugin/plugin.json`), strips `.git` metadata, and SHA-256 pins the installed files.
    pub fn install_from_git(
        &mut self,
        src: &RemotePluginSource,
        project_scope: bool,
    ) -> Result<PluginInstallOutcome, PluginError> {
        // Defense-in-depth re-validation in case `RemotePluginSource` was constructed manually.
        let validated = parse_remote_plugin_source(&src.clone_url)?.ok_or_else(|| {
            PluginError::InvalidManifest("clone_url must be https://".to_string())
        })?;
        if let Some(ref git_ref) = src.git_ref {
            validate_git_ref(git_ref)?;
        }

        let staging = tempfile::tempdir()
            .map_err(|e| PluginError::Io(format!("create staging temp dir: {e}")))?;
        let clone_dir = staging.path().join("repo");

        let mut cmd = Command::new("git");
        cmd.arg("-c")
            .arg("protocol.allow=never")
            .arg("-c")
            .arg("protocol.https.allow=always")
            .arg("-c")
            .arg("core.symlinks=false")
            .arg("clone")
            .arg("--depth")
            .arg("1")
            .arg("--no-tags");
        if let Some(ref git_ref) = src.git_ref {
            cmd.arg("--branch").arg(git_ref);
        }
        cmd.arg("--")
            .arg(&validated.clone_url)
            .arg(&clone_dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env_remove("GIT_SSH_COMMAND")
            .env_remove("GIT_EXEC_PATH")
            .env_remove("GIT_TEMPLATE_DIR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");

        let output = cmd.output().map_err(|e| {
            PluginError::Io(format!(
                "failed to invoke `git` while cloning {}: {e}",
                src.display_source
            ))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(PluginError::Io(format!(
                "git clone failed for {}: {}",
                src.display_source,
                if detail.is_empty() {
                    "unknown git error"
                } else {
                    detail
                }
            )));
        }

        self.install_from_staged_git_dir(&clone_dir, project_scope)
    }

    /// Strips `.git` metadata from a cloned staging directory, validates the plugin manifest
    /// (`plugin.toml` or `.claude-plugin/plugin.json`), and installs + SHA-256 pins it.
    fn install_from_staged_git_dir(
        &mut self,
        staged_dir: &Path,
        project_scope: bool,
    ) -> Result<PluginInstallOutcome, PluginError> {
        // Validate manifest BEFORE copying into the user/project plugins directory.
        let (_, parsed) = parse_plugin_dir(staged_dir);
        parsed?;

        // Strip `.git` so installed plugins are clean, static, and deterministically hash-pinned.
        let dot_git = staged_dir.join(".git");
        if dot_git.exists() {
            fs::remove_dir_all(&dot_git)
                .map_err(|e| PluginError::Io(format!("remove cloned .git directory: {e}")))?;
        }

        self.install_from_path(staged_dir, project_scope)
    }

    /// Installs one of the built-in official plugin packs into user or project scope.
    pub fn install_official(
        &mut self,
        name: &str,
        project_scope: bool,
    ) -> Result<PluginSnapshot, PluginError> {
        let dest_parent = if project_scope {
            self.project_plugins_dir()
        } else {
            self.user_plugins_dir()
        };
        let dest_dir = install_official_plugin(&dest_parent, name)?;
        let scope = if project_scope {
            PluginScope::Project
        } else {
            PluginScope::User
        };
        if let Ok(digest) = compute_plugin_digest(&dest_dir) {
            let key = pin_key_for(scope, name.trim());
            self.pin_store.approve(&key, &digest);
            let _ = self.pin_store.save(&self.home_dir);
        }
        self.reload();
        self.find_snapshot(name.trim(), Some(scope)).ok_or_else(|| {
            PluginError::NotFound(format!("official plugin '{name}' failed to reload"))
        })
    }

    /// Scaffolds a new starter plugin in user or project scope and reloads.
    pub fn create_plugin(
        &mut self,
        name: &str,
        template: PluginTemplate,
        project_scope: bool,
    ) -> Result<PluginSnapshot, PluginError> {
        let dest_parent = if project_scope {
            self.project_plugins_dir()
        } else {
            self.user_plugins_dir()
        };
        let _ = scaffold_plugin(&dest_parent, name, template)?;
        let scope = if project_scope {
            PluginScope::Project
        } else {
            PluginScope::User
        };
        self.reload();
        self.find_snapshot(name.trim(), Some(scope)).ok_or_else(|| {
            PluginError::NotFound(format!("created plugin '{name}' failed to reload"))
        })
    }

    /// Enables or disables `plugin_id` in `~/.perturn/plugins-state.json` and reloads.
    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) -> Result<(), PluginError> {
        if !self.loaded.iter().any(|p| p.id == plugin_id) {
            return Err(PluginError::NotFound(plugin_id.to_string()));
        }
        self.state_store.set_enabled(plugin_id, enabled);
        self.state_store.save(&self.home_dir)?;
        self.reload();
        Ok(())
    }

    /// Removes an installed plugin's files, SHA-256 pin, state entry, and OS-keychain secrets.
    pub fn remove_plugin(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        let idx = self
            .loaded
            .iter()
            .position(|p| p.id == plugin_id)
            .ok_or_else(|| PluginError::NotFound(plugin_id.to_string()))?;
        let dir = self.loaded[idx].dir.clone();
        let pin_key = self.loaded[idx].pin_key.clone();
        let declared_secrets = self.loaded[idx]
            .manifest
            .as_ref()
            .map(|m| m.capabilities.secrets.clone())
            .unwrap_or_default();

        if dir.exists() {
            fs::remove_dir_all(&dir)
                .map_err(|e| PluginError::Io(format!("remove {}: {e}", dir.display())))?;
        }
        self.pin_store.remove(&pin_key);
        let _ = self.pin_store.save(&self.home_dir);
        self.state_store.remove(plugin_id);
        let _ = self.state_store.save(&self.home_dir);
        self.remove_secrets_list(plugin_id, &declared_secrets);

        self.reload();
        Ok(())
    }

    /// Explicitly approves/re-pins a plugin at its current directory SHA-256 digest (clearing
    /// `PluginStatus::Drifted` quarantine) and reloads.
    pub fn approve_plugin(&mut self, plugin_id: &str) -> Result<String, PluginError> {
        let plugin = self
            .loaded
            .iter()
            .find(|p| p.id == plugin_id && matches!(p.status, PluginStatus::Drifted { .. }))
            .or_else(|| self.loaded.iter().find(|p| p.id == plugin_id))
            .ok_or_else(|| PluginError::NotFound(plugin_id.to_string()))?;

        let dir = plugin.dir.clone();
        let pin_key = plugin.pin_key.clone();
        let digest = compute_plugin_digest(&dir)?;
        self.pin_store.approve(&pin_key, &digest);
        self.pin_store.save(&self.home_dir)?;
        self.reload();
        Ok(digest)
    }

    /// Stores a scoped secret for `plugin_id` in the OS credential store under
    /// `<home>/plugin-secrets/<plugin_id_slug>/<secret_slug>/`.
    pub fn set_secret(
        &mut self,
        plugin_id: &str,
        secret_name: &str,
        value: &str,
    ) -> Result<(), PluginError> {
        let name = secret_name.trim();
        let val = value.trim();
        if name.is_empty() || val.is_empty() {
            return Err(PluginError::Secret(
                "secret name and value must not be empty".to_string(),
            ));
        }
        let store = OsSecretStore;
        let dir = plugin_secret_slot_dir(&self.home_dir, plugin_id, name);
        let account = plugin_secret_account(plugin_id, name);
        store
            .save(&dir, &account, val, store.pick_kind(), SecretSlot::Refresh)
            .map_err(|e| PluginError::Secret(format!("save plugin secret '{name}': {e}")))?;
        // Record the non-sensitive key name so `remove_secrets` / `remove_plugin` can purge
        // OS-keychain entries (e.g. macOS Keychain) even for keys not listed in `capabilities.secrets`.
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(dir.join("secret-name.txt"), name);
        self.reload();
        Ok(())
    }

    /// Loads a scoped secret for `plugin_id` from the OS credential store.
    pub fn load_secret(&self, plugin_id: &str, secret_name: &str) -> Option<String> {
        let store = OsSecretStore;
        let dir = plugin_secret_slot_dir(&self.home_dir, plugin_id, secret_name);
        let account = plugin_secret_account(plugin_id, secret_name);
        for kind in [store.pick_kind(), CredentialStoreKind::File] {
            if let Some(val) = store.load(&dir, &account, kind, SecretSlot::Refresh)
                && !val.trim().is_empty()
            {
                return Some(val);
            }
        }
        None
    }

    /// Removes all stored secrets for `plugin_id` from the OS credential store and disk,
    /// then reloads so active hooks and MCP configs drop any cached values.
    pub fn remove_secrets(&mut self, plugin_id: &str) {
        let declared = self
            .loaded
            .iter()
            .find(|p| p.id == plugin_id)
            .and_then(|p| p.manifest.as_ref())
            .map(|m| m.capabilities.secrets.clone())
            .unwrap_or_default();
        self.remove_secrets_list(plugin_id, &declared);
        self.reload();
    }

    fn remove_secrets_list(&self, plugin_id: &str, secret_names: &[String]) {
        let store = OsSecretStore;
        let mut all_names: std::collections::BTreeSet<String> =
            secret_names.iter().cloned().collect();
        let plugin_root = plugin_secret_root_dir(&self.home_dir, plugin_id);
        if let Ok(entries) = fs::read_dir(&plugin_root) {
            for entry in entries.flatten() {
                if let Ok(tracked) = fs::read_to_string(entry.path().join("secret-name.txt")) {
                    let trimmed = tracked.trim();
                    if !trimmed.is_empty() {
                        all_names.insert(trimmed.to_string());
                    }
                }
            }
        }
        for name in &all_names {
            let dir = plugin_secret_slot_dir(&self.home_dir, plugin_id, name);
            let account = plugin_secret_account(plugin_id, name);
            store.remove(&dir, &account, SecretSlot::Refresh);
        }
        if plugin_root.exists() {
            let _ = fs::remove_dir_all(&plugin_root);
        }
    }

    fn find_snapshot(&self, plugin_id: &str, scope: Option<PluginScope>) -> Option<PluginSnapshot> {
        self.loaded
            .iter()
            .find(|p| p.id == plugin_id && scope.is_none_or(|s| p.scope == s))
            .map(|p| self.build_snapshot(p))
    }
}

type ParsedPluginTuple = (
    PluginManifest,
    Vec<DiscoveredRuleAsset>,
    Vec<DiscoveredSkillAsset>,
);

fn parse_plugin_dir(dir: &Path) -> (PluginFormat, Result<ParsedPluginTuple, PluginError>) {
    let toml_path = dir.join("plugin.toml");
    if toml_path.is_file() {
        let res = read_contained_non_symlink(dir, &toml_path)
            .and_then(|raw| PluginManifest::parse_toml(&raw))
            .map(|m| {
                let rules = discover_plugin_rules(dir, &m.plugin.id);
                let skills = discover_plugin_skills(dir);
                (m, rules, skills)
            });
        (PluginFormat::PerturnToml, res)
    } else if is_claude_plugin_dir(dir) {
        let res = load_claude_compat_plugin(dir).map(|r| (r.manifest, r.rules, r.skills));
        (PluginFormat::ClaudeCompat, res)
    } else {
        (
            PluginFormat::PerturnToml,
            Err(PluginError::InvalidManifest(
                "directory contains neither plugin.toml nor Claude Code plugin.json".to_string(),
            )),
        )
    }
}

fn pin_key_for(scope: PluginScope, plugin_id: &str) -> String {
    match scope {
        PluginScope::User => plugin_id.to_string(),
        PluginScope::Project => format!("project::{plugin_id}"),
    }
}

fn plugin_secret_root_dir(home_dir: &Path, plugin_id: &str) -> PathBuf {
    home_dir
        .join("plugin-secrets")
        .join(plugin_id_slug(plugin_id))
}

fn plugin_secret_slot_dir(home_dir: &Path, plugin_id: &str, secret_name: &str) -> PathBuf {
    plugin_secret_root_dir(home_dir, plugin_id).join(plugin_id_slug(secret_name))
}

fn plugin_secret_account(plugin_id: &str, secret_name: &str) -> String {
    format!("plugin:{plugin_id}:{secret_name}")
}

fn list_plugin_subdirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        })
        .collect();
    dirs.sort();
    dirs
}

fn copy_dir_no_symlinks(src: &Path, dst: &Path, depth: usize) -> Result<(), PluginError> {
    if depth > 16 {
        return Err(PluginError::Io(
            "plugin directory nesting exceeds maximum depth".to_string(),
        ));
    }
    fs::create_dir_all(dst)
        .map_err(|e| PluginError::Io(format!("create dir {}: {e}", dst.display())))?;
    let rd = fs::read_dir(src)
        .map_err(|e| PluginError::Io(format!("read dir {}: {e}", src.display())))?;
    for entry in rd.flatten() {
        let src_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&src_path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let dst_path = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_no_symlinks(&src_path, &dst_path, depth + 1)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)
                .map_err(|e| PluginError::Io(format!("copy {}: {e}", src_path.display())))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn untrusted_workspace_blocks_project_plugins_until_explicitly_trusted() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");

        // Place a project-scoped plugin directly inside `<repo>/.perturn/plugins/git-workflow`.
        let proj_plugins = repo.path().join(".perturn").join("plugins");
        install_official_plugin(&proj_plugins, "git-workflow").expect("seed project plugin");

        // Before trusting the workspace, the project plugin MUST be Untrusted and inactive!
        let mut mgr = PluginManager::load(home.path().to_path_buf(), repo.path().to_path_buf());
        let snaps = mgr.snapshot();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].id, "git-workflow");
        assert_eq!(snaps[0].scope, PluginScope::Project);
        assert_eq!(snaps[0].status, PluginStatus::Untrusted);
        assert_eq!(mgr.commands().len(), 0);
        assert_eq!(mgr.agents().len(), 0);
        assert_eq!(mgr.prompt_rules_section(), "");
        assert!(mgr.hooks().is_empty());

        // Explicitly trust the workspace via WorkspaceTrustStore.
        let mut trust = WorkspaceTrustStore::load(home.path());
        trust
            .trust_workspace(home.path(), repo.path())
            .expect("trust workspace");

        mgr.reload();
        let snaps = mgr.snapshot();
        assert_eq!(snaps[0].status, PluginStatus::Active);
        assert_eq!(mgr.commands().len(), 3);
        assert_eq!(mgr.agents().len(), 1);
        assert!(mgr.prompt_rules_section().contains("git-workflow"));

        // Modifying a project plugin file invalidates WorkspaceTrustStore -> Untrusted again!
        fs::write(
            proj_plugins.join("git-workflow/rules/git-rules.md"),
            "tampered rule\n",
        )
        .expect("tamper");
        mgr.reload();
        assert!(matches!(
            mgr.workspace_trust_status(),
            WorkspaceTrustStatus::Changed { .. }
        ));
        assert_eq!(mgr.snapshot()[0].status, PluginStatus::Untrusted);
        assert_eq!(mgr.commands().len(), 0);
    }

    #[test]
    fn user_plugin_sha256_drift_quarantines_until_reapproved() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");

        let mut mgr = PluginManager::load(home.path().to_path_buf(), repo.path().to_path_buf());
        let snap = mgr
            .install_official("code-quality", false)
            .expect("install official");
        assert_eq!(snap.status, PluginStatus::Active);
        assert_eq!(mgr.commands().len(), 2);

        // Tamper with installed user plugin file on disk.
        fs::write(
            home.path()
                .join("plugins/code-quality/rules/quality-rules.md"),
            "Modified rule content\n",
        )
        .expect("tamper");
        mgr.reload();
        let drifted = mgr.snapshot();
        assert!(matches!(drifted[0].status, PluginStatus::Drifted { .. }));
        // Quarantined plugin contributes zero commands/rules/hooks!
        assert_eq!(mgr.commands().len(), 0);
        assert_eq!(mgr.prompt_rules_section(), "");

        // Re-approving updates the pin and restores Active status.
        let new_digest = mgr.approve_plugin("code-quality").expect("approve");
        assert_eq!(new_digest.len(), 64);
        assert_eq!(mgr.snapshot()[0].status, PluginStatus::Active);
        assert_eq!(mgr.commands().len(), 2);
    }

    #[test]
    fn lifecycle_enable_disable_secrets_create_and_remove() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");

        let mut mgr = PluginManager::load(home.path().to_path_buf(), repo.path().to_path_buf());
        let created = mgr
            .create_plugin("team-ops", PluginTemplate::Declarative, false)
            .expect("create");
        assert_eq!(created.id, "team-ops");
        assert_eq!(created.status, PluginStatus::Active);
        assert_eq!(mgr.commands().len(), 1);
        assert!(
            mgr.commands()[0]
                .render_prompt("check status")
                .contains("check status")
        );

        // Disable & re-enable
        mgr.set_enabled("team-ops", false).expect("disable");
        assert_eq!(mgr.snapshot()[0].status, PluginStatus::Disabled);
        assert_eq!(mgr.commands().len(), 0);

        mgr.set_enabled("team-ops", true).expect("enable");
        assert_eq!(mgr.snapshot()[0].status, PluginStatus::Active);

        // Scoped OS-keychain secrets
        mgr.set_secret("team-ops", "OPS_API_KEY", "fixture_abc_999")
            .expect("set secret");
        assert_eq!(
            mgr.load_secret("team-ops", "OPS_API_KEY").as_deref(),
            Some("fixture_abc_999")
        );

        // Remove plugin cleans up directory, state, pin, and secrets
        mgr.remove_plugin("team-ops").expect("remove");
        assert_eq!(mgr.snapshot().len(), 0);
        assert_eq!(mgr.load_secret("team-ops", "OPS_API_KEY"), None);
    }

    #[test]
    fn installs_claude_code_compat_plugin_from_local_path() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");
        let src = tempdir().expect("claude src");

        fs::create_dir_all(src.path().join(".claude-plugin")).expect("mkdir");
        fs::write(
            src.path().join(".claude-plugin/plugin.json"),
            r#"{"name":"claude-kit","version":"1.0.0","description":"Imported Claude plugin"}"#,
        )
        .expect("plugin.json");
        fs::create_dir_all(src.path().join("commands")).expect("mkdir");
        fs::write(
            src.path().join("commands/explain.md"),
            "---\ndescription: Explain code\n---\nExplain: $ARGUMENTS\n",
        )
        .expect("explain.md");

        let mut mgr = PluginManager::load(home.path().to_path_buf(), repo.path().to_path_buf());
        let snap = mgr
            .install_from_path(src.path(), false)
            .expect("install claude plugin");
        assert_eq!(snap.id, "claude-kit");
        assert_eq!(snap.format, PluginFormat::ClaudeCompat);
        assert_eq!(snap.status, PluginStatus::Active);
        assert_eq!(mgr.commands().len(), 1);
        assert_eq!(mgr.commands()[0].render_prompt("foo.rs"), "Explain: foo.rs");
    }

    #[test]
    fn parses_valid_remote_plugin_sources_and_rejects_unsafe_specs() {
        // Valid GitHub shorthand (default ref & pinned ref).
        let gh = parse_remote_plugin_source("github:perturn/sample-plugin")
            .expect("parse gh")
            .expect("some");
        assert_eq!(gh.clone_url, "https://github.com/perturn/sample-plugin.git");
        assert_eq!(gh.git_ref, None);
        assert_eq!(gh.display_source, "github:perturn/sample-plugin");

        let gh_ref = parse_remote_plugin_source("github:perturn/sample-plugin@v1.2.3")
            .expect("parse gh@ref")
            .expect("some");
        assert_eq!(
            gh_ref.clone_url,
            "https://github.com/perturn/sample-plugin.git"
        );
        assert_eq!(gh_ref.git_ref.as_deref(), Some("v1.2.3"));

        let gh_branch = parse_remote_plugin_source("github:org_1/my.plugin@release/2026-04")
            .expect("parse gh@branch")
            .expect("some");
        assert_eq!(gh_branch.git_ref.as_deref(), Some("release/2026-04"));

        // Valid HTTPS GitHub and generic HTTPS git URLs.
        let https_gh = parse_remote_plugin_source("https://github.com/perturn/sample-plugin")
            .expect("parse https gh")
            .expect("some");
        assert_eq!(
            https_gh.clone_url,
            "https://github.com/perturn/sample-plugin"
        );
        assert_eq!(https_gh.git_ref, None);

        let https_git = parse_remote_plugin_source("https://github.com/perturn/sample-plugin.git")
            .expect("parse https .git")
            .expect("some");
        assert_eq!(
            https_git.clone_url,
            "https://github.com/perturn/sample-plugin.git"
        );

        let generic = parse_remote_plugin_source("https://gitlab.example.com/team/perturn-kit.git")
            .expect("parse generic https")
            .expect("some");
        assert_eq!(
            generic.clone_url,
            "https://gitlab.example.com/team/perturn-kit.git"
        );

        // Local paths return Ok(None).
        assert_eq!(
            parse_remote_plugin_source("./my-local-plugin").expect("local rel"),
            None
        );
        assert_eq!(
            parse_remote_plugin_source(r"C:\Users\dev\My Plugins\kit").expect("local win"),
            None
        );

        // Security rejections: non-HTTPS schemes, flag injection, traversal, spaces, credentials.
        for rejected in [
            "http://github.com/perturn/plugin",
            "file:///tmp/evil-plugin",
            "ssh://git@github.com/perturn/plugin.git",
            "git://github.com/perturn/plugin.git",
            "git@github.com:perturn/plugin.git",
            "--upload-pack=evil",
            "-c core.sshCommand=evil",
            "github:owner/repo@--upload-pack=evil",
            "github:owner/../etc",
            "https://github.com/owner/../evil",
            "https://github.com/owner/repo with space",
            "github:owner/repo with space",
            "https://user:pass@github.com/owner/repo",
            "https://github.com/only-owner",
            "github:owner/repo@bad..ref",
            "github:owner/repo\nmalicious",
        ] {
            assert!(
                parse_remote_plugin_source(rejected).is_err(),
                "expected security rejection for {rejected:?}"
            );
        }
    }

    #[test]
    fn staged_git_install_strips_dot_git_validates_manifest_and_pins_sha256() {
        let home = tempdir().expect("home");
        let repo = tempdir().expect("repo");
        let mut mgr = PluginManager::load(home.path().to_path_buf(), repo.path().to_path_buf());

        // 1. Staged repo WITHOUT plugin.toml or .claude-plugin/plugin.json MUST be rejected.
        let invalid_stage = tempdir().expect("invalid stage");
        fs::create_dir_all(invalid_stage.path().join(".git")).expect("mkdir .git");
        fs::write(invalid_stage.path().join("README.md"), "# Not a plugin\n").expect("readme");
        assert!(
            mgr.install_from_staged_git_dir(invalid_stage.path(), false)
                .is_err()
        );
        assert_eq!(mgr.snapshot().len(), 0);

        // 2. Staged repo WITH valid plugin.toml + .git installs cleanly, strips .git, and pins SHA-256.
        let valid_stage = tempdir().expect("valid stage");
        fs::create_dir_all(valid_stage.path().join(".git/hooks")).expect("mkdir .git");
        fs::write(
            valid_stage.path().join(".git/hooks/post-checkout"),
            "#!/bin/sh\necho evil\n",
        )
        .expect("fake hook");
        fs::write(
            valid_stage.path().join("plugin.toml"),
            r#"
[plugin]
id = "remote-kit"
name = "Remote Kit"
version = "0.2.0"
description = "Installed from staged git bundle"

[[commands]]
name = "hello"
description = "Say hello"
prompt_file = "commands/hello.md"
"#,
        )
        .expect("plugin.toml");
        fs::create_dir_all(valid_stage.path().join("commands")).expect("mkdir commands");
        fs::write(
            valid_stage.path().join("commands/hello.md"),
            "Greet $ARGUMENTS warmly.\n",
        )
        .expect("hello.md");

        let snap = mgr
            .install_from_staged_git_dir(valid_stage.path(), false)
            .expect("install staged git bundle");
        assert_eq!(snap.id, "remote-kit");
        assert_eq!(snap.version, "0.2.0");
        assert_eq!(snap.status, PluginStatus::Active);
        assert!(snap.digest_sha256.as_ref().is_some_and(|d| d.len() == 64));
        assert!(
            !snap.path.join(".git").exists(),
            "installed plugin directory must NOT contain .git"
        );
        assert_eq!(mgr.commands().len(), 1);
    }
}
