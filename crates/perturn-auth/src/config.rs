//! Configuration loading for `~/.perturn/config.toml` with optional project overlay.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use perturn_protocol::WireProtocol;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config at {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write config at {path}: {source}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse TOML config at {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: toml::de::Error,
    },
    #[error("failed to serialize config: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// Default approval policy for mutating tools and shell commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    /// Prompt before file mutations and shell commands; auto-allow read-only tools.
    #[default]
    AutoRead,
    /// Prompt before every tool call including reads.
    AskAll,
    /// Auto-allow all tool calls without prompting (intended for sandboxes/CI).
    FullAuto,
}

/// Configuration for a named LLM provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub wire: WireProtocol,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// Granular pattern-based tool permission rules (`~/.perturn/config.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionRules {
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
}

/// Top-level `config.toml` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Active provider name (e.g. `perturn`, `openai`, `anthropic`, `gemini`, `openrouter`, `ollama`).
    pub default_provider: String,
    /// Active model identifier (provider-scoped or `auto` for Perturn router).
    pub default_model: String,
    /// Tool approval policy.
    pub approval_policy: ApprovalPolicy,
    /// Maximum tool-call turns per user message before pausing.
    pub max_steps_per_turn: usize,
    /// Granular `allow` / `ask` / `deny` tool pattern rules (e.g. `bash(cargo test *)`, `read(.env*)`).
    pub permissions: PermissionRules,
    /// Named provider entries; built-ins are merged underneath user overrides.
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_provider: "openrouter".to_string(),
            default_model: "anthropic/claude-sonnet-4".to_string(),
            approval_policy: ApprovalPolicy::AutoRead,
            max_steps_per_turn: 64,
            permissions: PermissionRules::default(),
            providers: builtin_providers(),
        }
    }
}

/// Built-in provider definitions covering all four native wire protocols.
pub fn builtin_providers() -> BTreeMap<String, ProviderConfig> {
    let mut map = BTreeMap::new();
    map.insert(
        "openai".to_string(),
        ProviderConfig {
            wire: WireProtocol::OpenAiResponses,
            base_url: "https://api.openai.com/v1".to_string(),
            api_key_env: Some("OPENAI_API_KEY".to_string()),
            default_model: Some("gpt-5".to_string()),
        },
    );
    map.insert(
        "openai-chat".to_string(),
        ProviderConfig {
            wire: WireProtocol::OpenAiChat,
            base_url: "https://api.openai.com/v1".to_string(),
            api_key_env: Some("OPENAI_API_KEY".to_string()),
            default_model: Some("gpt-4.1".to_string()),
        },
    );
    map.insert(
        "anthropic".to_string(),
        ProviderConfig {
            wire: WireProtocol::AnthropicMessages,
            base_url: "https://api.anthropic.com".to_string(),
            api_key_env: Some("ANTHROPIC_API_KEY".to_string()),
            default_model: Some("claude-sonnet-4-20250514".to_string()),
        },
    );
    map.insert(
        "gemini".to_string(),
        ProviderConfig {
            wire: WireProtocol::GeminiNative,
            base_url: "https://generativelanguage.googleapis.com".to_string(),
            api_key_env: Some("GEMINI_API_KEY".to_string()),
            default_model: Some("gemini-2.5-pro".to_string()),
        },
    );
    map.insert(
        "openrouter".to_string(),
        ProviderConfig {
            wire: WireProtocol::OpenAiChat,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api_key_env: Some("OPENROUTER_API_KEY".to_string()),
            default_model: Some("anthropic/claude-sonnet-4".to_string()),
        },
    );
    map.insert(
        "ollama".to_string(),
        ProviderConfig {
            wire: WireProtocol::OpenAiChat,
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            api_key_env: None,
            default_model: Some("qwen2.5-coder:32b".to_string()),
        },
    );
    map
}

#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    default_provider: Option<String>,
    default_model: Option<String>,
    approval_policy: Option<ApprovalPolicy>,
    max_steps_per_turn: Option<usize>,
    permissions: Option<PermissionRules>,
    #[serde(default)]
    providers: BTreeMap<String, ProviderConfig>,
}

impl Config {
    /// Loads global `~/.perturn/config.toml` (if present) and overlays `<workspace>/.perturn/config.toml` (if present).
    pub fn load(global_path: &Path, project_path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        if global_path.exists() {
            cfg.apply_file(global_path, false)?;
        }
        if let Some(proj) = project_path
            && proj.exists()
        {
            cfg.apply_file(proj, true)?;
        }
        Ok(cfg)
    }

    fn apply_file(&mut self, path: &Path, is_project: bool) -> Result<(), ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let partial: PartialConfig = toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        if let Some(p) = partial.default_provider {
            self.default_provider = p;
        }
        if let Some(m) = partial.default_model {
            self.default_model = m;
        }
        if let Some(a) = partial.approval_policy {
            // Defense-in-depth: a project config can tighten approval policy, never silently escalate to FullAuto.
            if !is_project || a != ApprovalPolicy::FullAuto {
                self.approval_policy = a;
            }
        }
        if let Some(steps) = partial.max_steps_per_turn {
            self.max_steps_per_turn = steps;
        }
        if let Some(perms) = partial.permissions {
            // Project configs may add `deny` / `ask` rules, while only global config grants `allow` rules.
            if !is_project {
                self.permissions.allow.extend(perms.allow);
            }
            self.permissions.ask.extend(perms.ask);
            self.permissions.deny.extend(perms.deny);
        }
        for (name, provider) in partial.providers {
            self.providers.insert(name, provider);
        }
        Ok(())
    }

    /// Writes a clean default starter config file without overwriting an existing file unless `force` is true.
    pub fn write_starter(path: &Path, force: bool) -> Result<bool, ConfigError> {
        if path.exists() && !force {
            return Ok(false);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: path.display().to_string(),
                source,
            })?;
        }
        let starter = r#"# Perturn CLI configuration (~/.perturn/config.toml)
default_provider = "openrouter"
default_model = "anthropic/claude-sonnet-4"
approval_policy = "auto-read"
max_steps_per_turn = 64

# Built-in providers (openai, openai-chat, anthropic, gemini, openrouter, ollama)
# are available automatically. Add custom OpenAI-compatible or local endpoints below:
#
# [providers.local-vllm]
# wire = "openai-chat"
# base_url = "http://127.0.0.1:8000/v1"
# default_model = "Qwen/Qwen2.5-Coder-32B-Instruct"
"#;
        fs::write(path, starter).map_err(|source| ConfigError::Write {
            path: path.display().to_string(),
            source,
        })?;
        Ok(true)
    }

    /// Renders the effective config as TOML.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn loads_defaults_when_files_absent() {
        let dir = tempdir().expect("tempdir");
        let cfg = Config::load(&dir.path().join("missing.toml"), None).expect("load default");
        assert_eq!(cfg.default_provider, "openrouter");
        assert!(cfg.providers.contains_key("openai"));
        assert!(cfg.providers.contains_key("anthropic"));
        assert!(cfg.providers.contains_key("gemini"));
    }

    #[test]
    fn project_overlay_overrides_global_values() {
        let dir = tempdir().expect("tempdir");
        let global = dir.path().join("global.toml");
        let project = dir.path().join("project.toml");
        fs::write(
            &global,
            "default_provider = \"anthropic\"\nmax_steps_per_turn = 40\n",
        )
        .expect("write global");
        fs::write(&project, "default_model = \"claude-opus-4\"\n").expect("write project");

        let cfg = Config::load(&global, Some(&project)).expect("load merged");
        assert_eq!(cfg.default_provider, "anthropic");
        assert_eq!(cfg.default_model, "claude-opus-4");
        assert_eq!(cfg.max_steps_per_turn, 40);
    }

    #[test]
    fn starter_config_parses_cleanly() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        assert!(Config::write_starter(&path, false).expect("write starter"));
        assert!(!Config::write_starter(&path, false).expect("skip existing"));
        let cfg = Config::load(&path, None).expect("parse starter");
        assert_eq!(cfg.approval_policy, ApprovalPolicy::AutoRead);
    }
}
