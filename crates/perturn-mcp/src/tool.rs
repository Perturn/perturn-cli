//! Bridges connected MCP tools into `perturn-tools::Tool` with lazy catalog activation
//! via the built-in `more_tools` tool so dozens of MCP tools don't bloat every prompt.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use perturn_protocol::ToolResultContent;
use perturn_tools::{
    DEFAULT_MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec,
    bound_output,
};
use serde_json::{Value, json};

use crate::sanitize::SanitizedMcpTool;
use crate::transport::McpClient;

/// Executable `perturn-tools::Tool` proxy forwarding invocations to a connected [`McpClient`].
pub struct McpProxyTool {
    client: Arc<dyn McpClient>,
    meta: SanitizedMcpTool,
}

impl McpProxyTool {
    pub fn new(client: Arc<dyn McpClient>, meta: SanitizedMcpTool) -> Self {
        Self { client, meta }
    }

    pub fn meta(&self) -> &SanitizedMcpTool {
        &self.meta
    }
}

#[async_trait]
impl Tool for McpProxyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.meta.qualified_name.clone(),
            description: format!("[MCP:{}] {}", self.meta.server_name, self.meta.description),
            input_schema: self.meta.input_schema.clone(),
            read_only: self.meta.read_only_hint,
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let res = self
            .client
            .call_tool(&self.meta.remote_name, input)
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        // Bound large text payloads so noisy MCP servers cannot blow the context window.
        let mut overflow = None;
        let mut bounded_blocks = Vec::with_capacity(res.content.len());
        for block in res.content {
            match block {
                ToolResultContent::Text { text } => {
                    let (clipped, spill) = bound_output(&text, DEFAULT_MAX_OUTPUT_BYTES);
                    if spill.is_some() {
                        overflow = spill;
                    }
                    bounded_blocks.push(ToolResultContent::Text { text: clipped });
                }
                ToolResultContent::Image { .. } => bounded_blocks.push(block),
            }
        }

        Ok(ToolOutput {
            content: bounded_blocks,
            is_error: res.is_error,
            diff: None,
            overflow_path: overflow,
        })
    }
}

/// Deferred catalog of discovered MCP tools waiting to be lazily activated by `more_tools`.
#[derive(Default)]
pub struct DeferredToolCatalog {
    entries: RwLock<BTreeMap<String, Arc<McpProxyTool>>>,
}

impl DeferredToolCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, tool: Arc<McpProxyTool>) {
        let name = tool.meta().qualified_name.clone();
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(name, tool);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }

    pub fn remove(&self, qualified_name: &str) {
        if let Ok(mut guard) = self.entries.write() {
            guard.remove(qualified_name);
        }
    }

    pub fn get(&self, qualified_name: &str) -> Option<Arc<McpProxyTool>> {
        self.entries
            .read()
            .ok()
            .and_then(|g| g.get(qualified_name).cloned())
    }

    pub fn len(&self) -> usize {
        self.entries.read().map_or(0, |g| g.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Searches deferred tools by server name, tool name, or description substring.
    pub fn search(&self, query: Option<&str>) -> Vec<SanitizedMcpTool> {
        let q = query.unwrap_or("").trim().to_ascii_lowercase();
        let Ok(guard) = self.entries.read() else {
            return Vec::new();
        };
        guard
            .values()
            .map(|t| t.meta().clone())
            .filter(|m| {
                q.is_empty()
                    || m.qualified_name.to_ascii_lowercase().contains(&q)
                    || m.server_name.to_ascii_lowercase().contains(&q)
                    || m.description.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    /// Activates matching deferred tools into `registry`, returning the activated names.
    pub fn activate(&self, names: &[String], registry: &ToolRegistry) -> Vec<String> {
        let Ok(guard) = self.entries.read() else {
            return Vec::new();
        };
        let mut activated = Vec::new();
        for req in names {
            let needle = req.trim();
            if let Some(tool) = guard.get(needle) {
                registry.register(Arc::clone(tool) as Arc<dyn Tool>);
                activated.push(needle.to_string());
                continue;
            }
            // Allow activating an entire MCP server by server name (e.g. `activate: ["github"]`).
            for (k, tool) in guard.iter() {
                if tool.meta().server_name.eq_ignore_ascii_case(needle) {
                    registry.register(Arc::clone(tool) as Arc<dyn Tool>);
                    activated.push(k.clone());
                }
            }
        }
        activated.sort();
        activated.dedup();
        activated
    }
}

/// Built-in `more_tools` tool allowing the LLM to search and activate deferred MCP tools on demand.
pub struct MoreToolsTool {
    catalog: Arc<DeferredToolCatalog>,
    registry: Arc<ToolRegistry>,
}

impl MoreToolsTool {
    pub fn new(catalog: Arc<DeferredToolCatalog>, registry: Arc<ToolRegistry>) -> Self {
        Self { catalog, registry }
    }
}

#[async_trait]
impl Tool for MoreToolsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "more_tools".to_string(),
            description: "Search and activate additional MCP tools on demand so unused schemas stay out of the context window. Pass `query` to search available tools, or `activate` with tool or server names to enable them for subsequent steps.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional keyword or MCP server name to search"
                    },
                    "activate": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Exact qualified tool names (mcp__server__tool) or server names to activate"
                    }
                }
            }),
            read_only: true,
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let mut out = String::new();

        if let Some(arr) = input.get("activate").and_then(Value::as_array) {
            let names: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
            let enabled = self.catalog.activate(&names, &self.registry);
            if enabled.is_empty() {
                let _ = writeln!(out, "No matching deferred tools found to activate.");
            } else {
                let _ = writeln!(
                    out,
                    "Activated {} tool(s) for this session: {}",
                    enabled.len(),
                    enabled.join(", ")
                );
            }
        }

        let query = input.get("query").and_then(Value::as_str);
        if query.is_some() || out.is_empty() {
            let found = self.catalog.search(query);
            if found.is_empty() {
                let _ = writeln!(out, "No deferred MCP tools available.");
            } else {
                let _ = writeln!(out, "Available MCP tools ({}):", found.len());
                for m in found.iter().take(40) {
                    let ro = if m.read_only_hint {
                        "read-only"
                    } else {
                        "mutating"
                    };
                    let _ = writeln!(
                        out,
                        "  - {} ({ro}): {}",
                        m.qualified_name,
                        m.description.lines().next().unwrap_or("")
                    );
                }
            }
        }

        Ok(ToolOutput::text(out.trim_end().to_string()))
    }
}
