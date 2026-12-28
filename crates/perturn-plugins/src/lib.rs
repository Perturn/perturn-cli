//! Perturn plugin runtime:
//! - Declarative `plugin.toml` manifests with capability declarations & validation
//! - Claude Code plugin layout compatibility (`.claude-plugin/plugin.json`, `commands/*.md`,
//!   `agents/*.md`, `skills/*/SKILL.md`, `rules/*.md`, `hooks/hooks.json`, `.mcp.json`)
//! - Deterministic SHA-256 content pinning (`~/.perturn/plugin-pins.json`) with drift quarantine
//! - Workspace Trust gating for project-scoped `<workspace>/.perturn/plugins/*`
//! - Scrubbed-environment command hooks implementing [`perturn_core::AgentHook`]
//! - Long-lived stdio JSON-RPC 2.0 plugin processes (`initialize`, `plugin.list_tools`,
//!   `plugin.invoke_tool`, `plugin.invoke_hook`)
//! - Official built-in plugin packs (`git-workflow`, `code-quality`, `security-guard`, `perturn-team`)
//!   and plugin scaffolding (`declarative`, `hook`, `mcp`, `rpc`)

pub mod claude_compat;
pub mod hooks;
pub mod manager;
pub mod manifest;
pub mod official;
pub mod rpc_plugin;

use thiserror::Error;

pub use claude_compat::{
    ClaudePluginLoadResult, DiscoveredRuleAsset, DiscoveredSkillAsset, discover_plugin_rules,
    discover_plugin_skills, is_claude_plugin_dir, load_claude_compat_plugin, strip_frontmatter,
};
pub use hooks::{HookDecision, PluginCommandHook, build_scrubbed_env};
pub use manager::{
    PluginAgentDef, PluginFormat, PluginInstallOutcome, PluginManager, PluginScope,
    PluginSlashCommand, PluginSnapshot, PluginStateStore, PluginStatus, PluginThemeDef,
    RemotePluginSource, parse_remote_plugin_source,
};
pub use manifest::{
    AgentSpec, CommandSpec, FilesystemCapability, HookEvent, HookSpec, McpTransportKind,
    PluginCapabilities, PluginManifest, PluginMcpServerSpec, PluginMeta, PluginPinRecord,
    PluginPinStatus, PluginPinStore, RESERVED_TOOL_NAMES, RpcPluginSpec, ThemeSpec,
    compute_plugin_digest, expand_command_prompt, is_reserved_tool_name, is_valid_plugin_id,
    plugin_id_slug, validate_plugin_tool_name, validate_relative_plugin_path,
};
pub use official::{
    OFFICIAL_PLUGINS, OfficialPluginInfo, PluginTemplate, install_official_plugin, scaffold_plugin,
};
pub use rpc_plugin::{RpcPluginClient, RpcPluginHook, RpcPluginTool};

/// Unified error type for plugin loading, validation, security checks, and execution.
#[derive(Debug, Error)]
pub enum PluginError {
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),
    #[error("plugin not found: {0}")]
    NotFound(String),
    #[error("plugin already exists: {0}")]
    AlreadyExists(String),
    #[error("plugin I/O error: {0}")]
    Io(String),
    #[error("plugin secret store error: {0}")]
    Secret(String),
    #[error("plugin RPC error: {0}")]
    Rpc(String),
    #[error("plugin hook error: {0}")]
    Hook(String),
}
