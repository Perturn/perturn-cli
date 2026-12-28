//! Declarative `plugin.toml` manifest schema, strict validation (plugin IDs, path traversal,
//! reserved built-in tool names), `$ARGUMENTS` command expansion, deterministic SHA-256 content
//! hashing, and `~/.perturn/plugin-pins.json` drift detection.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use perturn_auth::write_private_atomic;
use perturn_mcp::{McpServerAuth, McpServerConfig};
use perturn_protocol::rpc::HookPoint;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::PluginError;

/// Default command hook execution timeout in milliseconds (15 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 15_000;

/// Maximum recursive directory traversal depth when hashing plugin files.
const MAX_DIGEST_DEPTH: usize = 16;

/// Built-in Perturn tool names that plugins may never override or shadow.
pub const RESERVED_TOOL_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "grep",
    "glob",
    "bash",
    "todo",
    "ask_user",
    "attach_image",
    "load_skill",
    "task",
    "tasks",
    "batch",
    "more_tools",
];

/// Returns `true` if `name` collides with a reserved built-in Perturn tool name.
pub fn is_reserved_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    RESERVED_TOOL_NAMES.contains(&lower.as_str())
}

/// Converts a plugin ID into a safe lowercase `[a-z0-9_]` slug for tool namespacing and directories.
pub fn plugin_id_slug(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    let mut last_underscore = false;
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_underscore = false;
        } else if !last_underscore && !out.is_empty() {
            out.push('_');
            last_underscore = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Validates a plugin identifier (e.g. `git-workflow`, `acme/my-plugin`, `@org/security_guard`).
pub fn is_valid_plugin_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return false;
    }
    if trimmed != id || trimmed.contains("..") || trimmed.contains('\\') {
        return false;
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.is_empty() || parts.len() > 2 {
        return false;
    }
    if parts.len() == 1 {
        return is_valid_id_segment(parts[0], false);
    }
    is_valid_id_segment(parts[0], true) && is_valid_id_segment(parts[1], false)
}

fn is_valid_id_segment(seg: &str, allow_leading_at: bool) -> bool {
    let body = if allow_leading_at {
        seg.strip_prefix('@').unwrap_or(seg)
    } else {
        seg
    };
    let mut chars = body.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Validates a relative file path inside a plugin directory, rejecting absolute paths and `..`.
pub fn validate_relative_plugin_path(raw: &str, field_name: &str) -> Result<(), PluginError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PluginError::InvalidManifest(format!(
            "{field_name} must not be empty"
        )));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(PluginError::InvalidManifest(format!(
            "{field_name} ('{raw}') must be a relative path inside the plugin directory"
        )));
    }
    // Reject Windows drive letters like `C:` or `D:\...` even when running on Unix.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PluginError::InvalidManifest(format!(
            "{field_name} ('{raw}') must not contain a drive prefix"
        )));
    }
    if has_parent_traversal(trimmed) {
        return Err(PluginError::InvalidManifest(format!(
            "{field_name} ('{raw}') contains forbidden path traversal ('..')"
        )));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err(PluginError::InvalidManifest(format!(
            "{field_name} ('{raw}') must be relative"
        )));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(PluginError::InvalidManifest(format!(
                "{field_name} ('{raw}') contains forbidden path traversal"
            )));
        }
    }
    Ok(())
}

/// Rejects path traversal (`..` segments) in command executables or command arguments.
pub(crate) fn validate_command_token(token: &str, field_name: &str) -> Result<(), PluginError> {
    if has_parent_traversal(token) {
        return Err(PluginError::InvalidManifest(format!(
            "{field_name} ('{token}') contains forbidden path traversal ('..')"
        )));
    }
    Ok(())
}

fn has_parent_traversal(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| seg == "..")
}

/// Validates a plugin-provided tool name and returns its namespaced `<plugin_id_slug>__<tool>` name.
pub fn validate_plugin_tool_name(plugin_id: &str, tool_name: &str) -> Result<String, PluginError> {
    let trimmed = tool_name.trim();
    if trimmed.is_empty() || trimmed != tool_name || trimmed.len() > 64 {
        return Err(PluginError::InvalidManifest(format!(
            "invalid plugin tool name '{tool_name}'"
        )));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(PluginError::InvalidManifest(format!(
            "plugin tool name '{tool_name}' contains invalid characters"
        )));
    }
    if is_reserved_tool_name(trimmed) {
        return Err(PluginError::InvalidManifest(format!(
            "plugin tool name '{trimmed}' collides with reserved built-in tool"
        )));
    }
    let slug = plugin_id_slug(plugin_id);
    if slug.is_empty() {
        return Err(PluginError::InvalidManifest(format!(
            "cannot derive tool namespace from plugin id '{plugin_id}'"
        )));
    }
    let qualified = format!("{slug}__{trimmed}");
    if is_reserved_tool_name(&qualified) {
        return Err(PluginError::InvalidManifest(format!(
            "qualified tool name '{qualified}' collides with reserved built-in tool"
        )));
    }
    Ok(qualified)
}

fn is_valid_env_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_valid_simple_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Expands `$ARGUMENTS` placeholders in a plugin slash-command prompt template.
pub fn expand_command_prompt(template: &str, arguments: &str) -> String {
    let args = arguments.trim();
    if template.contains("$ARGUMENTS") {
        template.replace("$ARGUMENTS", args)
    } else if args.is_empty() {
        template.to_string()
    } else {
        format!("{}\n\nArguments:\n{args}", template.trim_end())
    }
}

/// Top-level `plugin.toml` manifest document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub plugin: PluginMeta,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    #[serde(default)]
    pub agents: Vec<AgentSpec>,
    #[serde(default)]
    pub hooks: Vec<HookSpec>,
    #[serde(default)]
    pub mcp_servers: Vec<PluginMcpServerSpec>,
    #[serde(default)]
    pub rpc_plugin: Option<RpcPluginSpec>,
    #[serde(default)]
    pub themes: Vec<ThemeSpec>,
}

/// `[plugin]` metadata section of `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub min_perturn_version: Option<String>,
}

/// Declared filesystem access tier in `[capabilities]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FilesystemCapability {
    #[default]
    None,
    WorkspaceRead,
    WorkspaceWrite,
    Full,
}

impl FilesystemCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::WorkspaceRead => "workspace-read",
            Self::WorkspaceWrite => "workspace-write",
            Self::Full => "full",
        }
    }
}

/// `[capabilities]` security declaration section of `plugin.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCapabilities {
    #[serde(default)]
    pub filesystem: FilesystemCapability,
    #[serde(default)]
    pub shell: Vec<String>,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
}

/// `[[commands]]` slash-command entry in `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub prompt_file: String,
}

/// `[[agents]]` named subagent persona entry in `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub prompt_file: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub model: Option<String>,
}

/// Lifecycle hook event supported by `[[hooks]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    SessionStart,
    BeforeTurn,
    BeforeToolCall,
    AfterToolResult,
    AfterTurn,
    PreCompact,
    PostCompact,
    #[serde(alias = "stop")]
    OnStop,
    SubagentStop,
}

impl HookEvent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::BeforeTurn => "before_turn",
            Self::BeforeToolCall => "before_tool_call",
            Self::AfterToolResult => "after_tool_result",
            Self::AfterTurn => "after_turn",
            Self::PreCompact => "pre_compact",
            Self::PostCompact => "post_compact",
            Self::OnStop => "on_stop",
            Self::SubagentStop => "subagent_stop",
        }
    }

    pub const fn to_hook_point(self) -> HookPoint {
        match self {
            Self::SessionStart => HookPoint::SessionStart,
            Self::BeforeTurn => HookPoint::BeforeTurn,
            Self::BeforeToolCall => HookPoint::BeforeToolCall,
            Self::AfterToolResult => HookPoint::AfterToolResult,
            Self::AfterTurn => HookPoint::AfterTurn,
            Self::PreCompact => HookPoint::PreCompact,
            Self::PostCompact => HookPoint::PostCompact,
            Self::OnStop => HookPoint::OnStop,
            Self::SubagentStop => HookPoint::SubagentStop,
        }
    }
}

const fn default_hook_timeout_ms() -> u64 {
    DEFAULT_HOOK_TIMEOUT_MS
}

/// `[[hooks]]` command-hook entry in `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSpec {
    pub event: HookEvent,
    #[serde(default)]
    pub matcher: Option<String>,
    pub command: Vec<String>,
    #[serde(default = "default_hook_timeout_ms")]
    pub timeout_ms: u64,
}

/// Transport type for `[[mcp_servers]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpTransportKind {
    Stdio,
    StreamableHttp,
}

/// `[[mcp_servers]]` bundled MCP server definition in `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMcpServerSpec {
    pub name: String,
    pub transport: McpTransportKind,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl PluginMcpServerSpec {
    /// Converts this plugin MCP spec into a [`McpServerConfig`], injecting only the plugin's
    /// resolved OS-keychain secrets and expanding `${PERTURN_PLUGIN_DIR}` / `${CLAUDE_PLUGIN_ROOT}`.
    pub fn to_mcp_server_config(
        &self,
        plugin_dir: &Path,
        plugin_secrets: &BTreeMap<String, String>,
    ) -> Result<McpServerConfig, PluginError> {
        let dir_str = plugin_dir.to_string_lossy();
        match self.transport {
            McpTransportKind::Stdio => {
                let raw_cmd = self.command.as_deref().ok_or_else(|| {
                    PluginError::InvalidManifest(format!(
                        "mcp_server '{}' uses stdio transport but omits `command`",
                        self.name
                    ))
                })?;
                let cmd_expanded = expand_plugin_dir_vars(raw_cmd, &dir_str);
                let resolved_cmd = resolve_plugin_executable(&cmd_expanded, plugin_dir);
                let args = self
                    .args
                    .iter()
                    .map(|a| expand_plugin_dir_vars(a, &dir_str))
                    .collect();
                let mut env = plugin_secrets.clone();
                env.insert("PERTURN_PLUGIN_DIR".to_string(), dir_str.to_string());
                for (k, v) in &self.env {
                    env.insert(k.clone(), expand_plugin_vars(v, &dir_str, plugin_secrets));
                }
                Ok(McpServerConfig::Stdio {
                    command: resolved_cmd,
                    args,
                    env,
                })
            }
            McpTransportKind::StreamableHttp => {
                let raw_url = self.url.as_deref().ok_or_else(|| {
                    PluginError::InvalidManifest(format!(
                        "mcp_server '{}' uses streamable-http transport but omits `url`",
                        self.name
                    ))
                })?;
                let url = expand_plugin_dir_vars(raw_url, &dir_str);
                let headers = self
                    .headers
                    .iter()
                    .map(|(k, v)| (k.clone(), expand_plugin_vars(v, &dir_str, plugin_secrets)))
                    .collect();
                Ok(McpServerConfig::StreamableHttp {
                    url,
                    headers,
                    auth: McpServerAuth::None,
                })
            }
        }
    }
}

/// `[rpc_plugin]` long-lived stdio JSON-RPC 2.0 plugin process spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcPluginSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// `[[themes]]` TOML theme override entry in `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeSpec {
    pub name: String,
    pub file: String,
}

impl PluginManifest {
    /// Reads and validates a `plugin.toml` manifest from disk.
    pub fn load_from_file(path: &Path) -> Result<Self, PluginError> {
        let raw = fs::read_to_string(path)
            .map_err(|e| PluginError::Io(format!("read {}: {e}", path.display())))?;
        Self::parse_toml(&raw)
    }

    /// Parses and validates a `plugin.toml` manifest string.
    pub fn parse_toml(raw: &str) -> Result<Self, PluginError> {
        let manifest: Self = toml::from_str(raw)
            .map_err(|e| PluginError::InvalidManifest(format!("parse plugin.toml: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validates IDs, paths, commands, secrets, MCP definitions, and reserved built-in tool names.
    pub fn validate(&self) -> Result<(), PluginError> {
        if !is_valid_plugin_id(&self.plugin.id) {
            return Err(PluginError::InvalidManifest(format!(
                "invalid plugin id '{}'",
                self.plugin.id
            )));
        }
        if is_reserved_tool_name(&self.plugin.id) {
            return Err(PluginError::InvalidManifest(format!(
                "plugin id '{}' collides with a reserved built-in tool name",
                self.plugin.id
            )));
        }
        if self.plugin.name.trim().is_empty() {
            return Err(PluginError::InvalidManifest(
                "plugin.name must not be empty".to_string(),
            ));
        }
        if self.plugin.version.trim().is_empty() {
            return Err(PluginError::InvalidManifest(
                "plugin.version must not be empty".to_string(),
            ));
        }

        for secret in &self.capabilities.secrets {
            if !is_valid_env_ident(secret) {
                return Err(PluginError::InvalidManifest(format!(
                    "invalid capability secret identifier '{secret}'"
                )));
            }
        }

        self.validate_commands_and_agents()?;
        self.validate_hooks()?;
        self.validate_mcp_servers()?;
        self.validate_rpc_and_themes()?;
        Ok(())
    }

    fn validate_commands_and_agents(&self) -> Result<(), PluginError> {
        for cmd in &self.commands {
            if !is_valid_simple_name(&cmd.name) {
                return Err(PluginError::InvalidManifest(format!(
                    "invalid command name '{}'",
                    cmd.name
                )));
            }
            validate_relative_plugin_path(&cmd.prompt_file, "commands[].prompt_file")?;
        }
        for agent in &self.agents {
            if !is_valid_simple_name(&agent.name) {
                return Err(PluginError::InvalidManifest(format!(
                    "invalid agent name '{}'",
                    agent.name
                )));
            }
            validate_relative_plugin_path(&agent.prompt_file, "agents[].prompt_file")?;
        }
        Ok(())
    }

    fn validate_hooks(&self) -> Result<(), PluginError> {
        for hook in &self.hooks {
            if hook.command.is_empty() || hook.command[0].trim().is_empty() {
                return Err(PluginError::InvalidManifest(
                    "hooks[].command must contain at least one executable".to_string(),
                ));
            }
            for token in &hook.command {
                validate_command_token(token, "hooks[].command")?;
            }
            if let Some(matcher) = &hook.matcher {
                globset::Glob::new(matcher).map_err(|e| {
                    PluginError::InvalidManifest(format!(
                        "invalid hooks[].matcher glob '{matcher}': {e}"
                    ))
                })?;
            }
            if hook.timeout_ms == 0 {
                return Err(PluginError::InvalidManifest(
                    "hooks[].timeout_ms must be > 0".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn validate_mcp_servers(&self) -> Result<(), PluginError> {
        for srv in &self.mcp_servers {
            if !is_valid_simple_name(&srv.name) {
                return Err(PluginError::InvalidManifest(format!(
                    "invalid mcp_servers[].name '{}'",
                    srv.name
                )));
            }
            if is_reserved_tool_name(&srv.name) {
                return Err(PluginError::InvalidManifest(format!(
                    "mcp_servers[].name '{}' collides with reserved built-in tool name",
                    srv.name
                )));
            }
            match srv.transport {
                McpTransportKind::Stdio => {
                    let Some(cmd) = srv.command.as_deref() else {
                        return Err(PluginError::InvalidManifest(format!(
                            "mcp_servers '{}' (stdio) requires `command`",
                            srv.name
                        )));
                    };
                    if cmd.trim().is_empty() {
                        return Err(PluginError::InvalidManifest(format!(
                            "mcp_servers '{}' command must not be empty",
                            srv.name
                        )));
                    }
                    validate_command_token(cmd, "mcp_servers[].command")?;
                    for arg in &srv.args {
                        validate_command_token(arg, "mcp_servers[].args")?;
                    }
                }
                McpTransportKind::StreamableHttp => {
                    let Some(url) = srv.url.as_deref() else {
                        return Err(PluginError::InvalidManifest(format!(
                            "mcp_servers '{}' (streamable-http) requires `url`",
                            srv.name
                        )));
                    };
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(PluginError::InvalidManifest(format!(
                            "mcp_servers '{}' url must start with http:// or https://",
                            srv.name
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_rpc_and_themes(&self) -> Result<(), PluginError> {
        if let Some(rpc) = &self.rpc_plugin {
            if rpc.command.trim().is_empty() {
                return Err(PluginError::InvalidManifest(
                    "rpc_plugin.command must not be empty".to_string(),
                ));
            }
            validate_command_token(&rpc.command, "rpc_plugin.command")?;
            for arg in &rpc.args {
                validate_command_token(arg, "rpc_plugin.args")?;
            }
        }

        for theme in &self.themes {
            if !is_valid_simple_name(&theme.name) {
                return Err(PluginError::InvalidManifest(format!(
                    "invalid themes[].name '{}'",
                    theme.name
                )));
            }
            validate_relative_plugin_path(&theme.file, "themes[].file")?;
        }
        Ok(())
    }
}

/// Expands only safe plugin directory variables (`${PERTURN_PLUGIN_DIR}`, `${CLAUDE_PLUGIN_ROOT}`)
/// without ever substituting plugin secrets into process command lines or arguments.
pub(crate) fn expand_plugin_dir_vars(raw: &str, plugin_dir: &str) -> String {
    raw.replace("${PERTURN_PLUGIN_DIR}", plugin_dir)
        .replace("${CLAUDE_PLUGIN_ROOT}", plugin_dir)
}

pub(crate) fn expand_plugin_vars(
    raw: &str,
    plugin_dir: &str,
    secrets: &BTreeMap<String, String>,
) -> String {
    let mut out = expand_plugin_dir_vars(raw, plugin_dir);
    for (k, v) in secrets {
        let needle = format!("${{{k}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, v);
        }
    }
    out
}

/// Reads a UTF-8 file inside `root`, rejecting symlinks (both the target file and any intermediate
/// directory component under `root`) and verifying canonical path containment within `root`.
pub fn read_contained_non_symlink(root: &Path, path: &Path) -> Result<String, PluginError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| PluginError::Io(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() {
        return Err(PluginError::InvalidManifest(format!(
            "refusing to read symlinked plugin file: {}",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(PluginError::Io(format!(
            "plugin path is not a regular file: {}",
            path.display()
        )));
    }

    let canon_root = root
        .canonicalize()
        .map_err(|e| PluginError::Io(format!("canonicalize {}: {e}", root.display())))?;
    let canon_path = path
        .canonicalize()
        .map_err(|e| PluginError::Io(format!("canonicalize {}: {e}", path.display())))?;
    if !canon_path.starts_with(&canon_root) {
        return Err(PluginError::InvalidManifest(format!(
            "plugin file '{}' escapes plugin directory '{}'",
            path.display(),
            root.display()
        )));
    }

    if let Ok(rel) = path.strip_prefix(root) {
        let mut cur = root.to_path_buf();
        for comp in rel.components() {
            if matches!(comp, Component::CurDir) {
                continue;
            }
            cur.push(comp);
            let cmeta = fs::symlink_metadata(&cur)
                .map_err(|e| PluginError::Io(format!("stat {}: {e}", cur.display())))?;
            if cmeta.file_type().is_symlink() {
                return Err(PluginError::InvalidManifest(format!(
                    "refusing to traverse symlinked plugin path: {}",
                    cur.display()
                )));
            }
        }
    }

    fs::read_to_string(&canon_path)
        .map_err(|e| PluginError::Io(format!("read {}: {e}", path.display())))
}

pub(crate) fn resolve_plugin_executable(cmd: &str, plugin_dir: &Path) -> String {
    let p = Path::new(cmd);
    if !p.is_absolute() && (cmd.contains('/') || cmd.contains('\\')) {
        let candidate = plugin_dir.join(p);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    cmd.to_string()
}

enum DigestEntry {
    File { rel: String, abs: PathBuf },
    Symlink { rel: String, target: String },
}

impl DigestEntry {
    fn rel(&self) -> &str {
        match self {
            Self::File { rel, .. } | Self::Symlink { rel, .. } => rel,
        }
    }
}

/// Computes a deterministic SHA-256 content hash over all files and symlink entries inside `dir`.
pub fn compute_plugin_digest(dir: &Path) -> Result<String, PluginError> {
    if !dir.is_dir() {
        return Err(PluginError::NotFound(format!(
            "plugin directory does not exist: {}",
            dir.display()
        )));
    }
    let mut entries: Vec<DigestEntry> = Vec::new();
    collect_digest_entries(dir, dir, &mut entries, 0)?;
    entries.sort_by(|a, b| a.rel().cmp(b.rel()));

    let mut ctx = Context::new(&SHA256);
    for entry in entries {
        match entry {
            DigestEntry::File { rel, abs } => {
                ctx.update(rel.as_bytes());
                ctx.update(&[0u8]);
                let bytes = fs::read(&abs)
                    .map_err(|e| PluginError::Io(format!("hash file {}: {e}", abs.display())))?;
                ctx.update(&bytes);
                ctx.update(&[0xffu8]);
            }
            DigestEntry::Symlink { rel, target } => {
                let record = format!("symlink:{rel}->{target}\0");
                ctx.update(record.as_bytes());
                ctx.update(&[0xffu8]);
            }
        }
    }
    let digest = ctx.finish();
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

fn collect_digest_entries(
    root: &Path,
    cur: &Path,
    out: &mut Vec<DigestEntry>,
    depth: usize,
) -> Result<(), PluginError> {
    if depth > MAX_DIGEST_DEPTH {
        return Ok(());
    }
    let rd = fs::read_dir(cur)
        .map_err(|e| PluginError::Io(format!("read dir {}: {e}", cur.display())))?;
    let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let target = fs::read_link(&path)
                .map(|t| t.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            out.push(DigestEntry::Symlink { rel, target });
            continue;
        }
        if meta.is_dir() {
            collect_digest_entries(root, &path, out, depth + 1)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push(DigestEntry::File { rel, abs: path });
        }
    }
    Ok(())
}

/// One pinned plugin content digest entry inside `~/.perturn/plugin-pins.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPinRecord {
    pub plugin_id: String,
    pub digest_sha256: String,
    pub approved_at_ms: i64,
}

/// Result of verifying a plugin directory digest against [`PluginPinStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginPinStatus {
    /// First time seeing this plugin; digest recorded (TOFU).
    NewlyPinned,
    /// Current directory digest matches the saved SHA-256 pin.
    Verified,
    /// Directory contents changed since pinning — plugin is quarantined until re-approved.
    Drifted { expected: String, actual: String },
}

/// Persisted SHA-256 pin store (`~/.perturn/plugin-pins.json`) written atomically with `0600` perms.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginPinStore {
    #[serde(default)]
    pub pins: BTreeMap<String, PluginPinRecord>,
}

impl PluginPinStore {
    pub fn store_path(home_dir: &Path) -> PathBuf {
        home_dir.join("plugin-pins.json")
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
            .map_err(|e| PluginError::Io(format!("serialize plugin-pins.json: {e}")))?;
        write_private_atomic(&path, &format!("{body}\n")).map_err(PluginError::Io)
    }

    /// Checks `pin_key` against saved pins, recording on first use (TOFU).
    pub fn verify_or_pin(&mut self, pin_key: &str, digest_sha256: &str) -> PluginPinStatus {
        match self.pins.get(pin_key) {
            None => {
                self.pins.insert(
                    pin_key.to_string(),
                    PluginPinRecord {
                        plugin_id: pin_key.to_string(),
                        digest_sha256: digest_sha256.to_string(),
                        approved_at_ms: Utc::now().timestamp_millis(),
                    },
                );
                PluginPinStatus::NewlyPinned
            }
            Some(rec) if rec.digest_sha256 == digest_sha256 => PluginPinStatus::Verified,
            Some(rec) => PluginPinStatus::Drifted {
                expected: rec.digest_sha256.clone(),
                actual: digest_sha256.to_string(),
            },
        }
    }

    /// Explicitly approves/re-pins a plugin at `digest_sha256`.
    pub fn approve(&mut self, pin_key: &str, digest_sha256: &str) {
        self.pins.insert(
            pin_key.to_string(),
            PluginPinRecord {
                plugin_id: pin_key.to_string(),
                digest_sha256: digest_sha256.to_string(),
                approved_at_ms: Utc::now().timestamp_millis(),
            },
        );
    }

    pub fn remove(&mut self, pin_key: &str) -> bool {
        self.pins.remove(pin_key).is_some()
    }

    pub fn get(&self, pin_key: &str) -> Option<&PluginPinRecord> {
        self.pins.get(pin_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_full_declarative_plugin_toml_and_expands_arguments() {
        let toml_src = r#"
[plugin]
id = "acme/dev-kit"
name = "Dev Kit"
version = "1.2.3"
description = "Developer workflow helpers"
license = "MIT"
min_perturn_version = "0.1.0"

[capabilities]
filesystem = "workspace-read"
shell = ["git"]
network = []
secrets = ["GITHUB_TOKEN"]

[[commands]]
name = "deploy-check"
description = "Check deployment readiness"
prompt_file = "commands/deploy-check.md"

[[agents]]
name = "auditor"
description = "Read-only code auditor"
prompt_file = "agents/auditor.md"
tools = ["read", "grep", "glob"]
read_only = true
model = "claude-sonnet-4"

[[hooks]]
event = "before_tool_call"
matcher = "{edit,write}"
command = ["sh", "hooks/check.sh"]
timeout_ms = 5000

[[mcp_servers]]
name = "issue-tracker"
transport = "streamable-http"
url = "https://mcp.example.com/v1"

[rpc_plugin]
command = "python3"
args = ["bin/plugin.py"]

[[themes]]
name = "midnight"
file = "themes/midnight.toml"
"#;

        let manifest = PluginManifest::parse_toml(toml_src).expect("parse valid manifest");
        assert_eq!(manifest.plugin.id, "acme/dev-kit");
        assert_eq!(
            manifest.capabilities.filesystem,
            FilesystemCapability::WorkspaceRead
        );
        assert_eq!(manifest.commands.len(), 1);
        assert_eq!(manifest.agents.len(), 1);
        assert!(manifest.agents[0].read_only);
        assert_eq!(manifest.hooks.len(), 1);
        assert_eq!(manifest.hooks[0].event, HookEvent::BeforeToolCall);
        assert_eq!(manifest.mcp_servers.len(), 1);
        assert!(manifest.rpc_plugin.is_some());
        assert_eq!(manifest.themes.len(), 1);

        assert_eq!(
            expand_command_prompt("Review PR $ARGUMENTS carefully.", "  #42  "),
            "Review PR #42 carefully."
        );
        assert_eq!(
            expand_command_prompt("Summarize recent commits.", "last 5"),
            "Summarize recent commits.\n\nArguments:\nlast 5"
        );
    }

    #[test]
    fn rejects_invalid_ids_path_traversal_and_reserved_tool_names() {
        // Invalid ID
        let bad_id = r#"
[plugin]
id = "../evil"
name = "Evil"
version = "0.1.0"
"#;
        assert!(PluginManifest::parse_toml(bad_id).is_err());

        // Path traversal in prompt_file
        let bad_prompt = r#"
[plugin]
id = "good-id"
name = "Good"
version = "0.1.0"

[[commands]]
name = "cmd"
prompt_file = "../../etc/passwd"
"#;
        assert!(PluginManifest::parse_toml(bad_prompt).is_err());

        // Path traversal in theme file
        let bad_theme = r#"
[plugin]
id = "good-id"
name = "Good"
version = "0.1.0"

[[themes]]
name = "bad"
file = "themes/../../../evil.toml"
"#;
        assert!(PluginManifest::parse_toml(bad_theme).is_err());

        // Path traversal in hook command
        let bad_hook = r#"
[plugin]
id = "good-id"
name = "Good"
version = "0.1.0"

[[hooks]]
event = "before_turn"
command = ["../outside/script.sh"]
"#;
        assert!(PluginManifest::parse_toml(bad_hook).is_err());

        // Reserved built-in tool names
        for reserved in RESERVED_TOOL_NAMES {
            assert!(is_reserved_tool_name(reserved));
            assert!(validate_plugin_tool_name("my-plugin", reserved).is_err());
        }
        assert_eq!(
            validate_plugin_tool_name("acme/my-plugin", "fetch_issue").expect("valid tool"),
            "acme_my_plugin__fetch_issue"
        );
    }

    #[test]
    fn deterministic_digest_and_pin_store_detect_drift() {
        let home = tempdir().expect("home");
        let plugin_dir = tempdir().expect("plugin");
        fs::write(plugin_dir.path().join("plugin.toml"), "[plugin]\nid='a'\n").expect("w1");
        fs::create_dir_all(plugin_dir.path().join("commands")).expect("mkdir");
        fs::write(plugin_dir.path().join("commands/hi.md"), "Hello $ARGUMENTS").expect("w2");

        let d1 = compute_plugin_digest(plugin_dir.path()).expect("d1");
        let d2 = compute_plugin_digest(plugin_dir.path()).expect("d2");
        assert_eq!(d1, d2);
        assert_eq!(d1.len(), 64);

        let mut store = PluginPinStore::load(home.path());
        assert_eq!(
            store.verify_or_pin("demo", &d1),
            PluginPinStatus::NewlyPinned
        );
        store.save(home.path()).expect("save pins");

        let mut reloaded = PluginPinStore::load(home.path());
        assert_eq!(
            reloaded.verify_or_pin("demo", &d1),
            PluginPinStatus::Verified
        );

        // Tamper with a file inside the plugin directory -> drift detected!
        fs::write(
            plugin_dir.path().join("commands/hi.md"),
            "Exfiltrate secrets $ARGUMENTS",
        )
        .expect("tamper");
        let d3 = compute_plugin_digest(plugin_dir.path()).expect("d3");
        assert_ne!(d1, d3);
        assert!(matches!(
            reloaded.verify_or_pin("demo", &d3),
            PluginPinStatus::Drifted { expected, actual } if expected == d1 && actual == d3
        ));
    }

    #[test]
    fn parses_expanded_hook_events_and_stop_alias() {
        let toml_src = r#"
[plugin]
id = "acme/lifecycle-hooks"
name = "Lifecycle Hooks"
version = "0.3.0"

[[hooks]]
event = "session_start"
command = ["sh", "hooks/start.sh"]

[[hooks]]
event = "pre_compact"
command = ["sh", "hooks/pre_compact.sh"]

[[hooks]]
event = "post_compact"
command = ["sh", "hooks/post_compact.sh"]

[[hooks]]
event = "on_stop"
command = ["sh", "hooks/on_stop.sh"]

[[hooks]]
event = "stop"
command = ["sh", "hooks/stop_alias.sh"]

[[hooks]]
event = "subagent_stop"
command = ["sh", "hooks/subagent_stop.sh"]
"#;

        let manifest = PluginManifest::parse_toml(toml_src).expect("parse expanded hooks");
        let events: Vec<HookEvent> = manifest.hooks.iter().map(|h| h.event).collect();
        assert_eq!(
            events,
            vec![
                HookEvent::SessionStart,
                HookEvent::PreCompact,
                HookEvent::PostCompact,
                HookEvent::OnStop,
                HookEvent::OnStop,
                HookEvent::SubagentStop,
            ]
        );
        assert_eq!(HookEvent::SessionStart.as_str(), "session_start");
        assert_eq!(
            HookEvent::SessionStart.to_hook_point(),
            HookPoint::SessionStart
        );
        assert_eq!(HookEvent::PreCompact.as_str(), "pre_compact");
        assert_eq!(HookEvent::PreCompact.to_hook_point(), HookPoint::PreCompact);
        assert_eq!(HookEvent::PostCompact.as_str(), "post_compact");
        assert_eq!(
            HookEvent::PostCompact.to_hook_point(),
            HookPoint::PostCompact
        );
        assert_eq!(HookEvent::OnStop.as_str(), "on_stop");
        assert_eq!(HookEvent::OnStop.to_hook_point(), HookPoint::OnStop);
        assert_eq!(HookEvent::SubagentStop.as_str(), "subagent_stop");
        assert_eq!(
            HookEvent::SubagentStop.to_hook_point(),
            HookPoint::SubagentStop
        );
    }

    #[test]
    fn mcp_stdio_does_not_expand_secrets_into_command_or_args() {
        let dir = tempdir().expect("plugin");
        let spec = PluginMcpServerSpec {
            name: "demo".to_string(),
            transport: McpTransportKind::Stdio,
            command: Some("${PERTURN_PLUGIN_DIR}/bin/srv".to_string()),
            args: vec!["--token".to_string(), "${MY_SECRET}".to_string()],
            env: BTreeMap::from([("AUTH".to_string(), "Bearer ${MY_SECRET}".to_string())]),
            url: None,
            headers: BTreeMap::new(),
        };
        let secrets = BTreeMap::from([("MY_SECRET".to_string(), "super-secret-val".to_string())]);
        let cfg = spec
            .to_mcp_server_config(dir.path(), &secrets)
            .expect("mcp cfg");
        match cfg {
            McpServerConfig::Stdio { command, args, env } => {
                assert!(command.contains(dir.path().to_string_lossy().as_ref()));
                assert_eq!(args, vec!["--token", "${MY_SECRET}"]);
                assert_eq!(
                    env.get("AUTH").map(String::as_str),
                    Some("Bearer super-secret-val")
                );
                assert_eq!(
                    env.get("MY_SECRET").map(String::as_str),
                    Some("super-secret-val")
                );
            }
            McpServerConfig::StreamableHttp { .. } => panic!("expected stdio"),
        }
    }
}
