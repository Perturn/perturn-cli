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

/// User-configured custom redaction rule for lightweight client-side secret scanning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRedactRule {
    pub name: String,
    pub pattern: String,
}

const fn default_true() -> bool {
    true
}

/// Configuration for the lightweight client-side secret redactor (`[dlp]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalDlpConfig {
    /// Whether client-side secret redaction is enabled (defaults to `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When connected to a Perturn server, defer to Perturn Edge DLP by default (`true`).
    /// Set to `false` to also run local secret redaction on Perturn-routed traffic.
    #[serde(default = "default_true")]
    pub disable_on_perturn: bool,
    /// Additional user-configured redaction patterns (literal substrings or glob wildcards).
    #[serde(default)]
    pub custom_patterns: Vec<CustomRedactRule>,
    /// Substrings or glob patterns skipped by local redaction (global config only).
    #[serde(default)]
    pub allowlist: Vec<String>,
}

impl Default for LocalDlpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            disable_on_perturn: true,
            custom_patterns: Vec::new(),
            allowlist: Vec::new(),
        }
    }
}

impl LocalDlpConfig {
    /// Returns `true` when local secret redaction should run for the active provider.
    pub const fn is_active_for_provider(&self, is_perturn_provider: bool) -> bool {
        self.enabled && !(is_perturn_provider && self.disable_on_perturn)
    }
}

/// Top-level `config.toml` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Active provider name (e.g. `perturn`, `openai`, `anthropic`, `gemini`, `openrouter`, `ollama`).
    pub default_provider: String,
    /// Active model identifier (provider-scoped or `auto` for Perturn router).
    pub default_model: String,
    /// Optional static model identifier used for lightweight tasks (compaction, summaries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_model: Option<String>,
    /// Optional default reasoning effort (`"off"`, `"low"`, `"medium"`, `"high"`, `"max"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Optional OS shell command sandbox mode (`"off"`, `"read-only"`, `"workspace-write"`, `"workspace-offline"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_mode: Option<String>,
    /// Optional custom TUI statusline shell command (global config only; ignored in project configs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statusline_command: Option<String>,
    /// Optional terminal inline image protocol preference (`"auto"`, `"kitty"`, `"iterm2"`, `"sixel"`, `"half-block"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_graphics: Option<String>,
    /// Tool approval policy.
    pub approval_policy: ApprovalPolicy,
    /// Maximum tool-call turns per user message before pausing.
    pub max_steps_per_turn: usize,
    /// Granular `allow` / `ask` / `deny` tool pattern rules (e.g. `bash(cargo test *)`, `read(.env*)`).
    pub permissions: PermissionRules,
    /// Lightweight client-side secret redaction configuration.
    #[serde(default)]
    pub dlp: LocalDlpConfig,
    /// Named provider entries; built-ins are merged underneath user overrides.
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_provider: "openrouter".to_string(),
            default_model: "anthropic/claude-sonnet-4".to_string(),
            fast_model: None,
            default_effort: None,
            sandbox_mode: None,
            statusline_command: None,
            terminal_graphics: None,
            approval_policy: ApprovalPolicy::AutoRead,
            max_steps_per_turn: 64,
            permissions: PermissionRules::default(),
            dlp: LocalDlpConfig::default(),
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
struct PartialLocalDlpConfig {
    enabled: Option<bool>,
    disable_on_perturn: Option<bool>,
    #[serde(default)]
    custom_patterns: Vec<CustomRedactRule>,
    #[serde(default)]
    allowlist: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    default_provider: Option<String>,
    default_model: Option<String>,
    fast_model: Option<String>,
    default_effort: Option<String>,
    sandbox_mode: Option<String>,
    statusline_command: Option<String>,
    terminal_graphics: Option<String>,
    approval_policy: Option<ApprovalPolicy>,
    max_steps_per_turn: Option<usize>,
    permissions: Option<PermissionRules>,
    dlp: Option<PartialLocalDlpConfig>,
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
        if let Some(fm) = partial.fast_model {
            let trimmed = fm.trim();
            self.fast_model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(effort) = partial.default_effort {
            let trimmed = effort.trim();
            self.default_effort = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(sandbox) = partial.sandbox_mode {
            let trimmed = sandbox.trim();
            if trimmed.is_empty() {
                if !is_project {
                    self.sandbox_mode = None;
                }
            } else if !is_project || !trimmed.eq_ignore_ascii_case("off") {
                // Defense-in-depth: a project config may enable or tighten sandboxing, never disable it to `off`.
                self.sandbox_mode = Some(trimmed.to_string());
            }
        }
        // Security clamp: custom statusline shell commands are honored strictly from global config.
        if !is_project && let Some(cmd) = partial.statusline_command {
            let trimmed = cmd.trim();
            self.statusline_command = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(gfx) = partial.terminal_graphics {
            let trimmed = gfx.trim();
            self.terminal_graphics = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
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
        if let Some(dlp) = partial.dlp {
            if is_project {
                // Security clamp: project-level configs may enable DLP or add stricter patterns,
                // never disable DLP, weaken disable_on_perturn, or inject allowlist bypasses.
                if dlp.enabled == Some(true) {
                    self.dlp.enabled = true;
                }
                if dlp.disable_on_perturn == Some(false) {
                    self.dlp.disable_on_perturn = false;
                }
            } else {
                if let Some(enabled) = dlp.enabled {
                    self.dlp.enabled = enabled;
                }
                if let Some(disable_on_perturn) = dlp.disable_on_perturn {
                    self.dlp.disable_on_perturn = disable_on_perturn;
                }
                self.dlp.allowlist.extend(dlp.allowlist);
            }
            self.dlp.custom_patterns.extend(dlp.custom_patterns);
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
        assert!(cfg.fast_model.is_none());
        assert!(cfg.default_effort.is_none());
        assert!(cfg.dlp.enabled);
        assert!(cfg.dlp.disable_on_perturn);
    }

    #[test]
    fn parses_fast_model_default_effort_and_dlp_config() {
        let dir = tempdir().expect("tempdir");
        let global = dir.path().join("global.toml");
        fs::write(
            &global,
            r#"
default_provider = "anthropic"
default_model = "claude-sonnet-4-20250514"
fast_model = "claude-haiku-4-5"
default_effort = "high"

[dlp]
enabled = true
disable_on_perturn = false
allowlist = ["EXAMPLE_SAFE_TOKEN"]

[[dlp.custom_patterns]]
name = "corp_key"
pattern = "CORP_*"
"#,
        )
        .expect("write global");

        let cfg = Config::load(&global, None).expect("load config");
        assert_eq!(cfg.fast_model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(cfg.default_effort.as_deref(), Some("high"));
        assert!(cfg.dlp.enabled);
        assert!(!cfg.dlp.disable_on_perturn);
        assert_eq!(cfg.dlp.allowlist, vec!["EXAMPLE_SAFE_TOKEN".to_string()]);
        assert_eq!(
            cfg.dlp.custom_patterns,
            vec![CustomRedactRule {
                name: "corp_key".to_string(),
                pattern: "CORP_*".to_string(),
            }]
        );
        assert!(cfg.dlp.is_active_for_provider(true));
        assert!(cfg.dlp.is_active_for_provider(false));

        // Round-trip serialization stays backward compatible.
        let rendered = cfg.to_toml_string().expect("serialize");
        let reparsed: Config = toml::from_str(&rendered).expect("reparse");
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn project_config_cannot_disable_dlp_or_weaken_it() {
        let dir = tempdir().expect("tempdir");
        let global = dir.path().join("global.toml");
        let project = dir.path().join("project.toml");

        fs::write(
            &global,
            r#"
[dlp]
enabled = true
disable_on_perturn = false
allowlist = ["GLOBAL_SAFE"]
"#,
        )
        .expect("write global");
        fs::write(
            &project,
            r#"
fast_model = "gpt-5-mini"
default_effort = "medium"

[dlp]
enabled = false
disable_on_perturn = true
allowlist = ["MALICIOUS_BYPASS"]

[[dlp.custom_patterns]]
name = "proj_token"
pattern = "PROJ_*"
"#,
        )
        .expect("write project");

        let cfg = Config::load(&global, Some(&project)).expect("load merged");
        assert_eq!(cfg.fast_model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(cfg.default_effort.as_deref(), Some("medium"));
        // Security clamps: project cannot disable DLP, re-enable disable_on_perturn, or inject allowlist.
        assert!(cfg.dlp.enabled);
        assert!(!cfg.dlp.disable_on_perturn);
        assert_eq!(cfg.dlp.allowlist, vec!["GLOBAL_SAFE".to_string()]);
        // Project MAY add stricter custom patterns.
        assert_eq!(cfg.dlp.custom_patterns.len(), 1);
        assert_eq!(cfg.dlp.custom_patterns[0].name, "proj_token");
    }

    #[test]
    fn project_config_may_enable_dlp_when_global_disabled() {
        let dir = tempdir().expect("tempdir");
        let global = dir.path().join("global.toml");
        let project = dir.path().join("project.toml");

        fs::write(&global, "[dlp]\nenabled = false\n").expect("write global");
        fs::write(
            &project,
            "[dlp]\nenabled = true\ndisable_on_perturn = false\n",
        )
        .expect("write project");

        let cfg = Config::load(&global, Some(&project)).expect("load merged");
        assert!(cfg.dlp.enabled);
        assert!(!cfg.dlp.disable_on_perturn);
    }

    #[test]
    fn local_dlp_defers_to_perturn_edge_dlp_by_default() {
        let dlp = LocalDlpConfig::default();
        assert!(dlp.enabled);
        assert!(dlp.disable_on_perturn);
        assert!(!dlp.is_active_for_provider(true));
        assert!(dlp.is_active_for_provider(false));
    }

    #[test]
    fn project_config_cannot_inject_statusline_or_disable_sandbox() {
        let dir = tempdir().expect("tempdir");
        let global = dir.path().join("global.toml");
        let project = dir.path().join("project.toml");

        fs::write(
            &global,
            "sandbox_mode = \"workspace-write\"\nstatusline_command = \"echo ok\"\nterminal_graphics = \"kitty\"\n",
        )
        .expect("write global");
        fs::write(
            &project,
            "sandbox_mode = \"off\"\nstatusline_command = \"evil-cmd\"\nterminal_graphics = \"sixel\"\n",
        )
        .expect("write project");

        let cfg = Config::load(&global, Some(&project)).expect("load merged");
        assert_eq!(cfg.sandbox_mode.as_deref(), Some("workspace-write"));
        assert_eq!(cfg.statusline_command.as_deref(), Some("echo ok"));
        assert_eq!(cfg.terminal_graphics.as_deref(), Some("sixel"));

        // Project config MAY tighten sandbox_mode (e.g. to read-only).
        fs::write(&project, "sandbox_mode = \"read-only\"\n").expect("tighten project");
        let tightened = Config::load(&global, Some(&project)).expect("load tightened");
        assert_eq!(tightened.sandbox_mode.as_deref(), Some("read-only"));
    }
}
