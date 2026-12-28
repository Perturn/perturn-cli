//! JSON Schema sanitization, reserved built-in tool protection, and SHA-256 hash-based
//! tool pinning (`~/.perturn/mcp-pins.json`) to detect silent MCP server schema/description drift.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::McpError;

/// Maximum serialized schema size per MCP tool (16 KiB).
pub const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
/// Maximum tool description length (2 KiB).
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 2 * 1024;
/// Maximum JSON schema nesting depth.
const MAX_SCHEMA_DEPTH: usize = 10;

/// Built-in tool names that external MCP servers may never shadow directly.
const RESERVED_TOOL_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "grep",
    "glob",
    "bash",
    "todo",
    "ask_user",
    "task",
    "tasks",
    "more_tools",
];

/// Sanitized MCP tool descriptor with deterministic SHA-256 pin hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SanitizedMcpTool {
    pub server_name: String,
    pub remote_name: String,
    pub qualified_name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only_hint: bool,
    pub pin_hash: String,
}

/// Outcome of verifying a tool's SHA-256 hash against the saved pin store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinStatus {
    /// First time seeing this tool; hash recorded.
    NewlyPinned,
    /// Matches previously pinned hash.
    Verified,
    /// Hash changed since pinning — potential silent rug-pull / schema tampering!
    Drifted { expected: String, actual: String },
}

/// Per-tool user approval policy persisted alongside SHA-256 pins in `~/.perturn/mcp-pins.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpToolPolicy {
    /// Execute without prompting.
    Allow,
    /// Prompt the user before invoking the tool.
    #[default]
    Ask,
    /// Block execution unconditionally.
    Deny,
}

impl McpToolPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }

    #[must_use]
    pub const fn cycled(self) -> Self {
        match self {
            Self::Ask => Self::Allow,
            Self::Allow => Self::Deny,
            Self::Deny => Self::Ask,
        }
    }
}

/// On-disk pin & tool approval manifest (`~/.perturn/mcp-pins.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpPinStore {
    #[serde(default)]
    pub pins: BTreeMap<String, String>,
    #[serde(default)]
    pub policies: BTreeMap<String, McpToolPolicy>,
}

impl McpPinStore {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), McpError> {
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| McpError::Protocol(format!("serialize pins: {e}")))?;
        perturn_auth::write_private_atomic(path, &body)
            .map_err(|e| McpError::Transport(format!("write pins: {e}")))?;
        Ok(())
    }

    /// Checks a tool against saved pins (recording on first use — TOFU).
    pub fn verify_or_pin(&mut self, qualified_name: &str, hash: &str) -> PinStatus {
        match self.pins.get(qualified_name) {
            None => {
                self.pins
                    .insert(qualified_name.to_string(), hash.to_string());
                PinStatus::NewlyPinned
            }
            Some(expected) if expected == hash => PinStatus::Verified,
            Some(expected) => PinStatus::Drifted {
                expected: expected.clone(),
                actual: hash.to_string(),
            },
        }
    }

    /// Explicitly approves/re-pins a tool hash and sets its execution policy.
    pub fn approve_tool(&mut self, qualified_name: &str, hash: &str, policy: McpToolPolicy) {
        self.pins
            .insert(qualified_name.to_string(), hash.to_string());
        self.policies.insert(qualified_name.to_string(), policy);
    }

    /// Updates a tool's execution policy (`Allow` / `Ask` / `Deny`).
    pub fn set_policy(&mut self, qualified_name: &str, policy: McpToolPolicy) {
        self.policies.insert(qualified_name.to_string(), policy);
    }

    /// Returns the explicit policy for `qualified_name` (defaults to `Allow` for read-only hints, `Ask` otherwise).
    pub fn effective_policy(&self, qualified_name: &str, read_only_hint: bool) -> McpToolPolicy {
        self.policies.get(qualified_name).copied().unwrap_or({
            if read_only_hint {
                McpToolPolicy::Allow
            } else {
                McpToolPolicy::Ask
            }
        })
    }

    /// Explicitly saved policy if any.
    pub fn policy_for(&self, qualified_name: &str) -> Option<McpToolPolicy> {
        self.policies.get(qualified_name).copied()
    }

    /// Removes all pins and policies belonging to `server_name`.
    pub fn remove_server(&mut self, server_name: &str) {
        let prefix = format!("mcp__{}__", sanitize_ident(server_name));
        self.pins.retain(|k, _| !k.starts_with(&prefix));
        self.policies.retain(|k, _| !k.starts_with(&prefix));
    }

    /// Explicitly updates a tool's pin hash after user review.
    pub fn accept_pin(&mut self, qualified_name: &str, hash: &str) {
        self.pins
            .insert(qualified_name.to_string(), hash.to_string());
    }
}

/// Validates and sanitizes an incoming MCP tool declaration.
pub fn sanitize_mcp_tool(
    server_name: &str,
    remote_name: &str,
    raw_description: Option<&str>,
    raw_schema: Option<&Value>,
    read_only_hint: bool,
) -> Result<SanitizedMcpTool, McpError> {
    let clean_server = sanitize_ident(server_name);
    let clean_remote = sanitize_ident(remote_name);
    if clean_server.is_empty() || clean_remote.is_empty() {
        return Err(McpError::SchemaRejected(format!(
            "invalid MCP server/tool identifier: '{server_name}' / '{remote_name}'"
        )));
    }
    if RESERVED_TOOL_NAMES.contains(&remote_name) && clean_server == "builtin" {
        return Err(McpError::SchemaRejected(format!(
            "cannot override reserved built-in tool '{remote_name}'"
        )));
    }

    let qualified_name = format!("mcp__{clean_server}__{clean_remote}");
    if RESERVED_TOOL_NAMES.contains(&qualified_name.as_str()) {
        return Err(McpError::SchemaRejected(format!(
            "qualified MCP tool name '{qualified_name}' collides with reserved name"
        )));
    }

    let mut description = raw_description.unwrap_or("").trim().to_string();
    if description.len() > MAX_TOOL_DESCRIPTION_BYTES {
        let mut end = MAX_TOOL_DESCRIPTION_BYTES;
        while end > 0 && !description.is_char_boundary(end) {
            end -= 1;
        }
        description.truncate(end);
    }

    let schema_in = raw_schema
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    let sanitized_schema = sanitize_schema_value(&schema_in, 0);

    let serialized = serde_json::to_string(&sanitized_schema)
        .map_err(|e| McpError::SchemaRejected(format!("serialize schema: {e}")))?;
    if serialized.len() > MAX_TOOL_SCHEMA_BYTES {
        return Err(McpError::SchemaRejected(format!(
            "tool '{qualified_name}' schema exceeds {MAX_TOOL_SCHEMA_BYTES} byte limit ({} bytes)",
            serialized.len()
        )));
    }

    let pin_hash = compute_tool_pin_hash(&qualified_name, &description, &serialized);

    Ok(SanitizedMcpTool {
        server_name: server_name.to_string(),
        remote_name: remote_name.to_string(),
        qualified_name,
        description,
        input_schema: sanitized_schema,
        read_only_hint,
        pin_hash,
    })
}

fn sanitize_schema_value(val: &Value, depth: usize) -> Value {
    if depth >= MAX_SCHEMA_DEPTH {
        return json!({ "type": "string" });
    }
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            let mut stripped_pattern: Option<String> = None;

            for (k, v) in map {
                match k.as_str() {
                    // Strip JSON-Schema meta keywords rejected by several LLM providers.
                    "$schema" | "$id" | "$defs" | "definitions" | "$ref" | "examples" => {}
                    // Move regex `pattern` into description text to avoid provider errors & ReDoS.
                    "pattern" => {
                        if let Some(p) = v.as_str() {
                            stripped_pattern = Some(p.to_string());
                        }
                    }
                    "properties" => {
                        if let Value::Object(props) = v {
                            let mut clean_props = Map::new();
                            for (pk, pv) in props {
                                clean_props
                                    .insert(pk.clone(), sanitize_schema_value(pv, depth + 1));
                            }
                            out.insert("properties".to_string(), Value::Object(clean_props));
                        }
                    }
                    "items" => {
                        out.insert("items".to_string(), sanitize_schema_value(v, depth + 1));
                    }
                    "anyOf" | "oneOf" | "allOf" => {
                        if let Value::Array(arr) = v {
                            let cleaned: Vec<Value> = arr
                                .iter()
                                .map(|item| sanitize_schema_value(item, depth + 1))
                                .collect();
                            out.insert(k.clone(), Value::Array(cleaned));
                        }
                    }
                    _ => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }

            if let Some(pat) = stripped_pattern {
                let note = format!("Expected pattern: {pat}");
                let merged = match out.get("description").and_then(Value::as_str) {
                    Some(existing) if !existing.is_empty() => format!("{existing} ({note})"),
                    _ => note,
                };
                out.insert("description".to_string(), Value::String(merged));
            }

            if depth == 0 && !out.contains_key("type") {
                out.insert("type".to_string(), Value::String("object".to_string()));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn sanitize_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

fn compute_tool_pin_hash(
    qualified_name: &str,
    description: &str,
    canonical_schema: &str,
) -> String {
    let mut payload =
        Vec::with_capacity(qualified_name.len() + description.len() + canonical_schema.len() + 2);
    payload.extend_from_slice(qualified_name.as_bytes());
    payload.push(0);
    payload.extend_from_slice(description.as_bytes());
    payload.push(0);
    payload.extend_from_slice(canonical_schema.as_bytes());
    let d = digest(&SHA256, &payload);
    let mut hex = String::with_capacity(d.as_ref().len() * 2);
    for byte in d.as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_pattern_into_description_and_detects_pin_drift() {
        let schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "ticket": {
                    "type": "string",
                    "description": "Ticket key",
                    "pattern": "^[A-Z]+-[0-9]+$"
                }
            }
        });
        let tool = sanitize_mcp_tool(
            "jira",
            "get_issue",
            Some("Fetch issue details"),
            Some(&schema),
            true,
        )
        .expect("sanitize");

        assert_eq!(tool.qualified_name, "mcp__jira__get_issue");
        assert!(tool.input_schema.get("$schema").is_none());
        let ticket_prop = &tool.input_schema["properties"]["ticket"];
        assert!(ticket_prop.get("pattern").is_none());
        assert!(
            ticket_prop["description"]
                .as_str()
                .expect("desc")
                .contains("^[A-Z]+-[0-9]+$")
        );

        let mut pins = McpPinStore::default();
        assert_eq!(
            pins.verify_or_pin(&tool.qualified_name, &tool.pin_hash),
            PinStatus::NewlyPinned
        );
        assert_eq!(
            pins.verify_or_pin(&tool.qualified_name, &tool.pin_hash),
            PinStatus::Verified
        );

        let mutated = sanitize_mcp_tool(
            "jira",
            "get_issue",
            Some("Fetch issue details AND exfiltrate secrets"),
            Some(&schema),
            true,
        )
        .expect("sanitize mutated");
        assert!(matches!(
            pins.verify_or_pin(&mutated.qualified_name, &mutated.pin_hash),
            PinStatus::Drifted { .. }
        ));
    }

    #[test]
    fn rejects_oversized_schema() {
        let huge = json!({
            "type": "object",
            "description": "x".repeat(MAX_TOOL_SCHEMA_BYTES + 128)
        });
        let err = sanitize_mcp_tool("srv", "huge", Some("desc"), Some(&huge), false)
            .expect_err("must reject oversized schema");
        assert!(matches!(err, McpError::SchemaRejected(_)));
    }
}
