//! Claude Code plugin layout compatibility layer.
//!
//! Detects and converts `.claude-plugin/plugin.json` (or root `plugin.json`), `commands/*.md`
//! (with optional YAML frontmatter), `agents/*.md`, `skills/*/SKILL.md`, `rules/*.md`,
//! `hooks/hooks.json` (`SessionStart`/`PreToolUse`/`PostToolUse`/`UserPromptSubmit`/`PreCompact`/
//! `PostCompact`/`Stop`/`SubagentStop`), and `.mcp.json`
//! into a unified validated [`PluginManifest`] plus discovered markdown rules and skills.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::PluginError;
use crate::manifest::{
    AgentSpec, CommandSpec, DEFAULT_HOOK_TIMEOUT_MS, FilesystemCapability, HookEvent, HookSpec,
    McpTransportKind, PluginCapabilities, PluginManifest, PluginMcpServerSpec, PluginMeta,
    is_valid_plugin_id, plugin_id_slug, validate_relative_plugin_path,
};

/// Maximum bytes read from a single rule or skill markdown file (32 KiB).
const MAX_ASSET_BYTES: usize = 32 * 1024;

/// Discovered markdown rule file (`rules/*.md`) inside a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRuleAsset {
    pub label: String,
    pub path: PathBuf,
    pub body: String,
}

/// Discovered `SKILL.md` pack (`skills/*/SKILL.md`) inside a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkillAsset {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub body: String,
}

/// Result of loading a Claude Code plugin directory into Perturn's unified plugin model.
#[derive(Debug, Clone)]
pub struct ClaudePluginLoadResult {
    pub manifest: PluginManifest,
    pub rules: Vec<DiscoveredRuleAsset>,
    pub skills: Vec<DiscoveredSkillAsset>,
}

/// Returns `true` when `dir` looks like a Claude Code plugin (`.claude-plugin/plugin.json` or `plugin.json`).
pub fn is_claude_plugin_dir(dir: &Path) -> bool {
    !dir.join("plugin.toml").is_file()
        && (dir.join(".claude-plugin").join("plugin.json").is_file()
            || dir.join("plugin.json").is_file())
}

/// Splits optional leading YAML frontmatter (`---\n...\n---\n`) from markdown body.
pub fn strip_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let after_open = if let Some(rest) = trimmed.strip_prefix("---\r\n") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("---\n") {
        rest
    } else {
        return (None, raw);
    };

    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped == "---" {
            let fm = &after_open[..offset];
            let body = &after_open[offset + line.len()..];
            return (Some(fm), body);
        }
        offset += line.len();
    }
    (None, raw)
}

/// Discovers `rules/*.md` files inside any plugin directory (native Perturn or Claude Code).
pub fn discover_plugin_rules(dir: &Path, plugin_id: &str) -> Vec<DiscoveredRuleAsset> {
    let rules_dir = dir.join("rules");
    let Ok(rd) = fs::read_dir(&rules_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let bounded = truncate_utf8(&raw, MAX_ASSET_BYTES);
        let (_, body) = strip_frontmatter(bounded);
        let body = body.trim();
        if body.is_empty() {
            continue;
        }
        let stem = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("rules.md");
        out.push(DiscoveredRuleAsset {
            label: format!("{plugin_id}/{stem}"),
            path,
            body: body.to_string(),
        });
    }
    out
}

/// Discovers `skills/*/SKILL.md` packs inside any plugin directory (native Perturn or Claude Code).
pub fn discover_plugin_skills(dir: &Path) -> Vec<DiscoveredSkillAsset> {
    let skills_dir = dir.join("skills");
    let Ok(rd) = fs::read_dir(&skills_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    let mut out = Vec::new();
    for skill_dir in dirs {
        let skill_md = skill_dir.join("SKILL.md");
        let Ok(raw) = fs::read_to_string(&skill_md) else {
            continue;
        };
        let bounded = truncate_utf8(&raw, MAX_ASSET_BYTES);
        let (fm, body) = strip_frontmatter(bounded);
        let fm_map = fm.map(parse_simple_yaml_frontmatter).unwrap_or_default();
        let fallback_name = skill_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("skill")
            .to_string();
        let name = fm_map
            .get("name")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name);
        let description = fm_map
            .get("description")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| first_summary_line(body, "Plugin skill"));
        out.push(DiscoveredSkillAsset {
            name,
            description,
            path: skill_md,
            body: body.trim().to_string(),
        });
    }
    out
}

/// Loads a Claude Code plugin directory and converts it into a validated [`PluginManifest`] + assets.
pub fn load_claude_compat_plugin(dir: &Path) -> Result<ClaudePluginLoadResult, PluginError> {
    let manifest_path = if dir.join(".claude-plugin").join("plugin.json").is_file() {
        dir.join(".claude-plugin").join("plugin.json")
    } else if dir.join("plugin.json").is_file() {
        dir.join("plugin.json")
    } else {
        return Err(PluginError::NotFound(format!(
            "no .claude-plugin/plugin.json or plugin.json in {}",
            dir.display()
        )));
    };

    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| PluginError::Io(format!("read {}: {e}", manifest_path.display())))?;
    let json: Value = serde_json::from_str(&raw)
        .map_err(|e| PluginError::InvalidManifest(format!("parse plugin.json: {e}")))?;

    let plugin = parse_claude_plugin_meta(dir, &json);
    let commands = discover_claude_commands(dir, json.get("commands"))?;
    let agents = discover_claude_agents(dir, json.get("agents"))?;
    let hooks = discover_claude_hooks(dir, json.get("hooks"))?;
    let mcp_servers = discover_claude_mcp_servers(dir, &json)?;
    let rules = discover_plugin_rules(dir, &plugin.id);
    let skills = discover_plugin_skills(dir);

    let capabilities = PluginCapabilities {
        filesystem: if hooks.is_empty() && mcp_servers.is_empty() {
            FilesystemCapability::WorkspaceRead
        } else {
            FilesystemCapability::WorkspaceWrite
        },
        shell: if hooks.is_empty() {
            Vec::new()
        } else {
            vec!["hook".to_string()]
        },
        network: Vec::new(),
        secrets: Vec::new(),
    };

    let manifest = PluginManifest {
        plugin,
        capabilities,
        commands,
        agents,
        hooks,
        mcp_servers,
        rpc_plugin: None,
        themes: Vec::new(),
    };
    manifest.validate()?;

    Ok(ClaudePluginLoadResult {
        manifest,
        rules,
        skills,
    })
}

fn parse_claude_plugin_meta(dir: &Path, json: &Value) -> PluginMeta {
    let fallback_id = dir
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| "claude-plugin".to_string(), plugin_id_slug);

    let name = json
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| fallback_id.clone(), ToString::to_string);

    let id = json
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                if is_valid_plugin_id(&name) {
                    name.clone()
                } else {
                    plugin_id_slug(&name)
                }
            },
            ToString::to_string,
        );

    let version = json
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0.1.0")
        .to_string();

    let description = json
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let license = json
        .get("license")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    PluginMeta {
        id,
        name,
        version,
        description,
        license,
        min_perturn_version: None,
    }
}

fn discover_claude_commands(
    dir: &Path,
    override_val: Option<&Value>,
) -> Result<Vec<CommandSpec>, PluginError> {
    let subdirs = resolve_asset_dirs(dir, override_val, "commands")?;
    let mut out = Vec::new();
    for subdir in subdirs {
        let Ok(rd) = fs::read_dir(&subdir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();
        for file in files {
            let Ok(raw) = fs::read_to_string(&file) else {
                continue;
            };
            let (fm, body) = strip_frontmatter(&raw);
            let fm_map = fm.map(parse_simple_yaml_frontmatter).unwrap_or_default();
            let stem = file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("command");
            let name = fm_map
                .get("name")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.to_string());
            let description = fm_map
                .get("description")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| first_summary_line(body, "Plugin command"));
            let rel = file
                .strip_prefix(dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            out.push(CommandSpec {
                name,
                description,
                prompt_file: rel,
            });
        }
    }
    Ok(out)
}

fn discover_claude_agents(
    dir: &Path,
    override_val: Option<&Value>,
) -> Result<Vec<AgentSpec>, PluginError> {
    let subdirs = resolve_asset_dirs(dir, override_val, "agents")?;
    let mut out = Vec::new();
    for subdir in subdirs {
        let Ok(rd) = fs::read_dir(&subdir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();
        for file in files {
            let Ok(raw) = fs::read_to_string(&file) else {
                continue;
            };
            let (fm, body) = strip_frontmatter(&raw);
            let fm_map = fm.map(parse_simple_yaml_frontmatter).unwrap_or_default();
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("agent");
            let name = fm_map
                .get("name")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.to_string());
            let description = fm_map
                .get("description")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| first_summary_line(body, "Plugin agent"));
            let tools = fm_map
                .get("tools")
                .map(|raw_tools| parse_tool_list(raw_tools))
                .unwrap_or_default();
            let explicit_ro = fm_map
                .get("read_only")
                .or_else(|| fm_map.get("readOnly"))
                .and_then(|v| match v.to_ascii_lowercase().as_str() {
                    "true" | "yes" => Some(true),
                    "false" | "no" => Some(false),
                    _ => None,
                });
            let read_only = explicit_ro.unwrap_or_else(|| {
                !tools.is_empty()
                    && tools
                        .iter()
                        .all(|t| matches!(t.as_str(), "read" | "grep" | "glob"))
            });
            let model = fm_map
                .get("model")
                .cloned()
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("inherit"));
            let rel = file
                .strip_prefix(dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            out.push(AgentSpec {
                name,
                description,
                prompt_file: rel,
                tools,
                read_only,
                model,
            });
        }
    }
    Ok(out)
}

fn discover_claude_hooks(
    dir: &Path,
    override_val: Option<&Value>,
) -> Result<Vec<HookSpec>, PluginError> {
    let hooks_json = if let Some(val) = override_val {
        if let Some(rel) = val.as_str() {
            let clean = rel.trim_start_matches("./");
            validate_relative_plugin_path(clean, "plugin.json hooks")?;
            let path = dir.join(clean);
            if !path.is_file() {
                return Ok(Vec::new());
            }
            let raw = fs::read_to_string(&path)
                .map_err(|e| PluginError::Io(format!("read {}: {e}", path.display())))?;
            serde_json::from_str::<Value>(&raw)
                .map_err(|e| PluginError::InvalidManifest(format!("parse hooks json: {e}")))?
        } else if val.is_object() {
            val.clone()
        } else {
            return Ok(Vec::new());
        }
    } else {
        let default_path = dir.join("hooks").join("hooks.json");
        if !default_path.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&default_path)
            .map_err(|e| PluginError::Io(format!("read {}: {e}", default_path.display())))?;
        serde_json::from_str::<Value>(&raw)
            .map_err(|e| PluginError::InvalidManifest(format!("parse hooks/hooks.json: {e}")))?
    };

    let root = hooks_json
        .get("hooks")
        .and_then(Value::as_object)
        .or_else(|| hooks_json.as_object());
    let Some(map) = root else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    for (event_name, entries) in map {
        let Some(event) = map_claude_hook_event(event_name) else {
            continue;
        };
        let Some(arr) = entries.as_array() else {
            continue;
        };
        for entry in arr {
            let matcher = entry
                .get("matcher")
                .and_then(Value::as_str)
                .and_then(convert_claude_matcher);

            if let Some(nested) = entry.get("hooks").and_then(Value::as_array) {
                for hook_obj in nested {
                    if let Some(spec) = parse_claude_hook_object(event, matcher.clone(), hook_obj) {
                        out.push(spec);
                    }
                }
            } else if let Some(spec) = parse_claude_hook_object(event, matcher, entry) {
                out.push(spec);
            }
        }
    }
    Ok(out)
}

fn parse_claude_hook_object(
    event: HookEvent,
    matcher: Option<String>,
    obj: &Value,
) -> Option<HookSpec> {
    if let Some(kind) = obj.get("type").and_then(Value::as_str)
        && kind != "command"
    {
        return None;
    }

    let command = match obj.get("command")? {
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        Value::String(s) => parse_command_string(s),
        _ => return None,
    };
    if command.is_empty() {
        return None;
    }

    let timeout_ms = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .or_else(|| {
            obj.get("timeout")
                .and_then(Value::as_u64)
                .map(|secs| secs.saturating_mul(1000))
        })
        .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS)
        .max(100);

    Some(HookSpec {
        event,
        matcher,
        command,
        timeout_ms,
    })
}

fn discover_claude_mcp_servers(
    dir: &Path,
    plugin_json: &Value,
) -> Result<Vec<PluginMcpServerSpec>, PluginError> {
    let mut sources: Vec<Value> = Vec::new();
    let dot_mcp = dir.join(".mcp.json");
    if dot_mcp.is_file() {
        let raw = fs::read_to_string(&dot_mcp)
            .map_err(|e| PluginError::Io(format!("read {}: {e}", dot_mcp.display())))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| PluginError::InvalidManifest(format!("parse .mcp.json: {e}")))?;
        sources.push(parsed);
    }
    if let Some(inline) = plugin_json
        .get("mcpServers")
        .or_else(|| plugin_json.get("mcp_servers"))
    {
        if let Some(rel) = inline.as_str() {
            let clean = rel.trim_start_matches("./");
            validate_relative_plugin_path(clean, "plugin.json mcpServers")?;
            let path = dir.join(clean);
            if path.is_file() {
                let raw = fs::read_to_string(&path)
                    .map_err(|e| PluginError::Io(format!("read {}: {e}", path.display())))?;
                let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                    PluginError::InvalidManifest(format!("parse mcpServers file: {e}"))
                })?;
                sources.push(parsed);
            }
        } else if inline.is_object() {
            sources.push(inline.clone());
        }
    }

    let mut out = Vec::new();
    for src in sources {
        let map_opt = src
            .get("mcpServers")
            .or_else(|| src.get("servers"))
            .and_then(Value::as_object)
            .or_else(|| src.as_object());
        let Some(map) = map_opt else {
            continue;
        };
        for (name, cfg) in map {
            let Some(obj) = cfg.as_object() else {
                continue;
            };
            if let Some(url) = obj.get("url").and_then(Value::as_str) {
                let headers = extract_string_map(obj.get("headers"));
                out.push(PluginMcpServerSpec {
                    name: name.clone(),
                    transport: McpTransportKind::StreamableHttp,
                    command: None,
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    url: Some(url.to_string()),
                    headers,
                });
            } else if let Some(command) = obj.get("command").and_then(Value::as_str) {
                let args = obj
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let env = extract_string_map(obj.get("env"));
                out.push(PluginMcpServerSpec {
                    name: name.clone(),
                    transport: McpTransportKind::Stdio,
                    command: Some(command.to_string()),
                    args,
                    env,
                    url: None,
                    headers: BTreeMap::new(),
                });
            }
        }
    }
    Ok(out)
}

fn extract_string_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_string());
        }
    }
    out
}

fn resolve_asset_dirs(
    dir: &Path,
    override_val: Option<&Value>,
    default_subdir: &str,
) -> Result<Vec<PathBuf>, PluginError> {
    let mut out = Vec::new();
    match override_val {
        Some(Value::String(s)) => {
            let clean = s.trim().trim_start_matches("./");
            validate_relative_plugin_path(clean, default_subdir)?;
            out.push(dir.join(clean));
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let clean = s.trim().trim_start_matches("./");
                    validate_relative_plugin_path(clean, default_subdir)?;
                    out.push(dir.join(clean));
                }
            }
        }
        _ => {
            out.push(dir.join(default_subdir));
        }
    }
    Ok(out)
}

fn map_claude_hook_event(name: &str) -> Option<HookEvent> {
    match name {
        "SessionStart" | "session_start" => Some(HookEvent::SessionStart),
        "UserPromptSubmit" | "before_turn" => Some(HookEvent::BeforeTurn),
        "PreToolUse" | "before_tool_call" => Some(HookEvent::BeforeToolCall),
        "PostToolUse" | "after_tool_result" => Some(HookEvent::AfterToolResult),
        "after_turn" => Some(HookEvent::AfterTurn),
        "PreCompact" | "pre_compact" => Some(HookEvent::PreCompact),
        "PostCompact" | "post_compact" => Some(HookEvent::PostCompact),
        "Stop" | "on_stop" | "stop" => Some(HookEvent::OnStop),
        "SubagentStop" | "subagent_stop" => Some(HookEvent::SubagentStop),
        _ => None,
    }
}

fn convert_claude_matcher(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" || trimmed == ".*" {
        return None;
    }
    if trimmed.contains('|') {
        let parts: Vec<String> = trimmed
            .split('|')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_claude_tool_name)
            .collect();
        if parts.is_empty() {
            return None;
        }
        if parts.len() == 1 {
            return Some(parts[0].clone());
        }
        return Some(format!("{{{}}}", parts.join(",")));
    }
    Some(normalize_claude_tool_name(trimmed))
}

fn normalize_claude_tool_name(raw: &str) -> String {
    match raw.trim() {
        "Read" => "read".to_string(),
        "Write" => "write".to_string(),
        "Edit" | "MultiEdit" => "edit".to_string(),
        "Grep" => "grep".to_string(),
        "Glob" | "LS" => "glob".to_string(),
        "Bash" => "bash".to_string(),
        "TodoWrite" | "TodoRead" => "todo".to_string(),
        "AskUserQuestion" => "ask_user".to_string(),
        "Task" => "task".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn parse_tool_list(raw: &str) -> Vec<String> {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split([',', '\n'])
        .map(|s| s.trim().trim_start_matches('-').trim())
        .map(|s| s.trim_matches(['"', '\'']))
        .filter(|s| !s.is_empty())
        .map(normalize_claude_tool_name)
        .collect()
}

fn parse_command_string(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let has_shell_syntax = trimmed
        .chars()
        .any(|c| matches!(c, '|' | '&' | ';' | '>' | '<' | '`' | '\n'));
    if has_shell_syntax {
        #[cfg(windows)]
        {
            return vec!["cmd".to_string(), "/C".to_string(), trimmed.to_string()];
        }
        #[cfg(not(windows))]
        {
            return vec!["sh".to_string(), "-c".to_string(), trimmed.to_string()];
        }
    }
    split_simple_argv(trimmed)
}

fn split_simple_argv(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;

    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            Some(_) | None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

/// Parses flat `key: value` pairs (and simple multi-line YAML lists) from YAML frontmatter.
fn parse_simple_yaml_frontmatter(fm: &str) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut current_key: Option<String> = None;

    for line in fm.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(ref key) = current_key {
                let entry = map.entry(key.clone()).or_default();
                if !entry.is_empty() {
                    entry.push(',');
                }
                entry.push_str(item.trim().trim_matches(['"', '\'']));
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches(['"', '\'']).to_string();
            current_key = Some(key.clone());
            if !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

fn first_summary_line(body: &str, fallback: &str) -> String {
    body.lines()
        .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
        .unwrap_or(fallback)
        .trim()
        .chars()
        .take(160)
        .collect()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn seed_claude_plugin_fixture(root: &Path) {
        fs::create_dir_all(root.join(".claude-plugin")).expect("mkdir");
        fs::write(
            root.join(".claude-plugin/plugin.json"),
            r#"{"name":"claude-helper","version":"2.0.0","description":"Claude Code compatible plugin","license":"MIT"}"#,
        )
        .expect("plugin.json");

        fs::create_dir_all(root.join("commands")).expect("mkdir commands");
        fs::write(
            root.join("commands/audit.md"),
            "---\ndescription: Run security audit\n---\nAudit target: $ARGUMENTS\n",
        )
        .expect("audit.md");

        fs::create_dir_all(root.join("agents")).expect("mkdir agents");
        fs::write(
            root.join("agents/reviewer.md"),
            "---\nname: reviewer\ndescription: Code reviewer\ntools: Read, Grep, Glob\n---\nReview the diff carefully.\n",
        )
        .expect("reviewer.md");

        fs::create_dir_all(root.join("skills/rust-perf")).expect("mkdir skills");
        fs::write(
            root.join("skills/rust-perf/SKILL.md"),
            "---\nname: rust-perf\ndescription: Rust profiling tips\n---\nUse flamegraphs.\n",
        )
        .expect("SKILL.md");

        fs::create_dir_all(root.join("rules")).expect("mkdir rules");
        fs::write(root.join("rules/style.md"), "Always write unit tests.\n").expect("style.md");

        fs::create_dir_all(root.join("hooks")).expect("mkdir hooks");
        fs::write(
            root.join("hooks/hooks.json"),
            r#"{
                "hooks": {
                    "PreToolUse": [{"matcher":"Edit|Write","hooks":[{"type":"command","command":"sh hooks/check.sh","timeout":12}]}],
                    "PostToolUse": [{"matcher":"Bash","hooks":[{"type":"command","command":"sh hooks/post.sh"}]}],
                    "UserPromptSubmit": [{"command":"sh hooks/turn.sh"}],
                    "Stop": [{"command":"sh hooks/stop.sh"}]
                }
            }"#,
        )
        .expect("hooks.json");
    }

    #[test]
    fn loads_full_claude_code_plugin_layout() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        seed_claude_plugin_fixture(root);

        assert!(is_claude_plugin_dir(root));
        let loaded = load_claude_compat_plugin(root).expect("load claude plugin");
        assert_eq!(loaded.manifest.plugin.id, "claude-helper");
        assert_eq!(loaded.manifest.plugin.version, "2.0.0");

        assert_eq!(loaded.manifest.commands.len(), 1);
        assert_eq!(loaded.manifest.commands[0].name, "audit");
        assert_eq!(
            loaded.manifest.commands[0].description,
            "Run security audit"
        );

        assert_eq!(loaded.manifest.agents.len(), 1);
        assert_eq!(loaded.manifest.agents[0].name, "reviewer");
        assert_eq!(
            loaded.manifest.agents[0].tools,
            vec!["read", "grep", "glob"]
        );
        assert!(loaded.manifest.agents[0].read_only);

        assert_eq!(loaded.skills.len(), 1);
        assert_eq!(loaded.skills[0].name, "rust-perf");
        assert_eq!(loaded.rules.len(), 1);
        assert!(loaded.rules[0].body.contains("Always write unit tests"));

        assert_eq!(loaded.manifest.hooks.len(), 4);
        let pre = loaded
            .manifest
            .hooks
            .iter()
            .find(|h| h.event == HookEvent::BeforeToolCall)
            .expect("PreToolUse");
        assert_eq!(pre.matcher.as_deref(), Some("{edit,write}"));
        assert_eq!(pre.timeout_ms, 12_000);
        assert!(
            loaded
                .manifest
                .hooks
                .iter()
                .any(|h| h.event == HookEvent::AfterToolResult
                    && h.matcher.as_deref() == Some("bash"))
        );
        assert!(
            loaded
                .manifest
                .hooks
                .iter()
                .any(|h| h.event == HookEvent::BeforeTurn)
        );
        assert!(
            loaded
                .manifest
                .hooks
                .iter()
                .any(|h| h.event == HookEvent::OnStop)
        );
    }

    #[test]
    fn maps_expanded_claude_code_hook_events() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join(".claude-plugin")).expect("mkdir");
        fs::write(
            root.join(".claude-plugin/plugin.json"),
            r#"{"name":"lifecycle-compat","version":"1.0.0"}"#,
        )
        .expect("plugin.json");
        fs::create_dir_all(root.join("hooks")).expect("mkdir hooks");
        fs::write(
            root.join("hooks/hooks.json"),
            r#"{
                "hooks": {
                    "SessionStart": [{"command":"sh hooks/start.sh"}],
                    "PreCompact": [{"command":"sh hooks/pre_compact.sh"}],
                    "PostCompact": [{"command":"sh hooks/post_compact.sh"}],
                    "Stop": [{"command":"sh hooks/stop.sh"}],
                    "SubagentStop": [{"command":"sh hooks/subagent_stop.sh"}]
                }
            }"#,
        )
        .expect("hooks.json");

        let loaded = load_claude_compat_plugin(root).expect("load expanded claude hooks");
        assert_eq!(loaded.manifest.hooks.len(), 5);
        for expected in [
            HookEvent::SessionStart,
            HookEvent::PreCompact,
            HookEvent::PostCompact,
            HookEvent::OnStop,
            HookEvent::SubagentStop,
        ] {
            assert!(
                loaded.manifest.hooks.iter().any(|h| h.event == expected),
                "missing mapped hook event {expected:?}"
            );
        }
    }
}
