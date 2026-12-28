//! Persistent cross-session structured Markdown memories (`user` and `project` scopes)
//! plus built-in `memory_save` and `memory_forget` tools.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use perturn_auth::write_private_atomic;
use perturn_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Hard cap on the memory index injected into the system prompt (8 KiB).
pub const MAX_MEMORY_INDEX_BYTES: usize = 8 * 1024;

/// Storage scope for a persistent memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    User,
    Project,
}

impl MemoryScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

impl FromStr for MemoryScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            other => Err(format!(
                "invalid memory scope '{other}' (expected 'user' or 'project')"
            )),
        }
    }
}

/// Semantic category for a persistent memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    User,
    Project,
    Feedback,
    Reference,
}

impl MemoryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Feedback => "feedback",
            Self::Reference => "reference",
        }
    }
}

impl FromStr for MemoryKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            "feedback" => Ok(Self::Feedback),
            "reference" => Ok(Self::Reference),
            other => Err(format!(
                "invalid memory kind '{other}' (expected 'user', 'project', 'feedback', or 'reference')"
            )),
        }
    }
}

/// One parsed Markdown memory document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub scope: MemoryScope,
    pub name: String,
    pub kind: MemoryKind,
    pub description: String,
    pub updated_at: String,
    pub body: String,
    pub path: PathBuf,
}

/// Reads and writes structured Markdown memories in `<home_dir>/memory/*.md` (user scope)
/// and `<workspace>/.perturn/memory/*.md` (project scope).
#[derive(Debug, Clone)]
pub struct MemoryStore {
    user_dir: PathBuf,
    project_dir: PathBuf,
}

impl MemoryStore {
    pub fn new(home_dir: &Path, workspace_root: &Path) -> Self {
        Self {
            user_dir: home_dir.join("memory"),
            project_dir: workspace_root.join(".perturn").join("memory"),
        }
    }

    pub fn dir_for_scope(&self, scope: MemoryScope) -> &Path {
        match scope {
            MemoryScope::User => &self.user_dir,
            MemoryScope::Project => &self.project_dir,
        }
    }

    /// Lists all valid Markdown memories across user and project scopes in deterministic order.
    pub fn list_memories(&self) -> Vec<MemoryEntry> {
        let mut entries = Vec::new();
        for scope in [MemoryScope::User, MemoryScope::Project] {
            let dir = self.dir_for_scope(scope);
            let Ok(rd) = fs::read_dir(dir) else {
                continue;
            };
            for item in rd.flatten() {
                let path = item.path();
                if path.is_symlink() || !path.is_file() {
                    continue;
                }
                if !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                {
                    continue;
                }
                if let Ok(raw) = fs::read_to_string(&path)
                    && let Some(entry) = parse_memory_markdown(scope, &path, &raw)
                {
                    entries.push(entry);
                }
            }
        }
        entries.sort_by(|a, b| (a.scope, &a.name).cmp(&(b.scope, &b.name)));
        entries
    }

    /// Creates or updates a structured Markdown memory file atomically.
    pub fn save_memory(
        &self,
        scope: MemoryScope,
        name: &str,
        kind: MemoryKind,
        description: &str,
        body: &str,
    ) -> Result<MemoryEntry, String> {
        let slug = sanitize_memory_name(name)?;
        let clean_desc = sanitize_frontmatter_line(description);
        let updated_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let trimmed_body = body.trim();
        let path = self.dir_for_scope(scope).join(format!("{slug}.md"));

        let mut content = String::new();
        let _ = writeln!(content, "---");
        let _ = writeln!(content, "name: {slug}");
        let _ = writeln!(content, "kind: {}", kind.as_str());
        let _ = writeln!(content, "description: {clean_desc}");
        let _ = writeln!(content, "updated_at: {updated_at}");
        let _ = writeln!(content, "---");
        if !trimmed_body.is_empty() {
            content.push('\n');
            content.push_str(trimmed_body);
            content.push('\n');
        }

        write_private_atomic(&path, &content)?;
        Ok(MemoryEntry {
            scope,
            name: slug,
            kind,
            description: clean_desc,
            updated_at,
            body: trimmed_body.to_string(),
            path,
        })
    }

    /// Deletes a memory file by scope and name. Returns `Ok(true)` if removed, `Ok(false)` if absent.
    pub fn delete_memory(&self, scope: MemoryScope, name: &str) -> Result<bool, String> {
        let slug = sanitize_memory_name(name)?;
        let path = self.dir_for_scope(scope).join(format!("{slug}.md"));
        if !path.exists() {
            return Ok(false);
        }
        fs::remove_file(&path).map_err(|e| format!("delete memory {}: {e}", path.display()))?;
        Ok(true)
    }

    /// Renders a concise system-prompt index of all persisted memories, strictly bounded to 8 KiB.
    pub fn render_prompt_index(&self) -> String {
        let memories = self.list_memories();
        if memories.is_empty() {
            return String::new();
        }

        let trailer = "\n... (memory index truncated at 8 KiB)\n";
        let budget = MAX_MEMORY_INDEX_BYTES.saturating_sub(trailer.len());
        let mut out = String::from("## Persistent Memories\n");
        let mut truncated = false;

        for mem in &memories {
            let mut entry_block = String::new();
            let _ = writeln!(
                entry_block,
                "- [{}/{}] **{}**: {}",
                mem.scope.as_str(),
                mem.kind.as_str(),
                mem.name,
                mem.description
            );
            if !mem.body.is_empty() {
                let first_line = mem.body.lines().next().unwrap_or("").trim();
                if !first_line.is_empty() {
                    let snippet = clip_utf8(first_line, 240);
                    let _ = writeln!(entry_block, "  {snippet}");
                }
            }
            if out.len() + entry_block.len() > budget {
                truncated = true;
                break;
            }
            out.push_str(&entry_block);
        }

        if truncated {
            out.push_str(trailer);
        }
        out
    }
}

fn sanitize_memory_name(raw: &str) -> Result<String, String> {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == ' ' || ch == '.') && !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        return Err(
            "memory name must contain at least one ASCII alphanumeric character".to_string(),
        );
    }
    if slug.len() > 80 {
        Ok(slug[..80].trim_end_matches('-').to_string())
    } else {
        Ok(slug)
    }
}

fn sanitize_frontmatter_line(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ").trim().to_string()
}

fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn parse_memory_markdown(scope: MemoryScope, path: &Path, raw: &str) -> Option<MemoryEntry> {
    let normalized = raw.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    let end_idx = rest.find("\n---")?;
    let frontmatter = &rest[..end_idx];
    let after = &rest[end_idx + 4..];
    let body = after.trim().to_string();

    let mut name = None;
    let mut kind = None;
    let mut description = String::new();
    let mut updated_at = String::new();

    for line in frontmatter.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').to_string();
        match key {
            "name" if !val.is_empty() => name = Some(val),
            "kind" => kind = MemoryKind::from_str(&val).ok(),
            "description" => description = val,
            "updated_at" => updated_at = val,
            _ => {}
        }
    }

    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("memory")
        .to_string();
    Some(MemoryEntry {
        scope,
        name: name.unwrap_or(fallback_name),
        kind: kind.unwrap_or(MemoryKind::Project),
        description,
        updated_at,
        body,
        path: path.to_path_buf(),
    })
}

// ---- Built-in tools ----

/// Built-in `memory_save` tool allowing the agent to persist cross-session memories.
pub struct MemorySaveTool {
    store: Arc<MemoryStore>,
}

impl MemorySaveTool {
    pub fn new(store: Arc<MemoryStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for MemorySaveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory_save".to_string(),
            description: "Save or update a structured Markdown memory for future sessions (user or project scope).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["user", "project"],
                        "description": "Where to store the memory ('project' under .perturn/memory or 'user' under ~/.perturn/memory). Defaults to 'project'."
                    },
                    "name": { "type": "string", "description": "Short kebab-case memory identifier" },
                    "kind": {
                        "type": "string",
                        "enum": ["user", "project", "feedback", "reference"],
                        "description": "Category of the memory"
                    },
                    "description": { "type": "string", "description": "One-line summary shown in the system prompt index" },
                    "body": { "type": "string", "description": "Full Markdown memory content" }
                },
                "required": ["name", "kind", "description", "body"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let scope_raw = input
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("project");
        let scope = MemoryScope::from_str(scope_raw).map_err(ToolError::InvalidInput)?;
        let name = required_str(&input, "name")?;
        let kind_raw = required_str(&input, "kind")?;
        let kind = MemoryKind::from_str(kind_raw).map_err(ToolError::InvalidInput)?;
        let description = required_str(&input, "description")?;
        let body = required_str(&input, "body")?;

        let saved = self
            .store
            .save_memory(scope, name, kind, description, body)
            .map_err(ToolError::Execution)?;
        Ok(ToolOutput::text(format!(
            "Saved {}/{} memory '{}' ({})",
            saved.scope.as_str(),
            saved.kind.as_str(),
            saved.name,
            saved.path.display()
        )))
    }
}

/// Built-in `memory_forget` tool allowing the agent to delete an obsolete persistent memory.
pub struct MemoryForgetTool {
    store: Arc<MemoryStore>,
}

impl MemoryForgetTool {
    pub fn new(store: Arc<MemoryStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for MemoryForgetTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory_forget".to_string(),
            description: "Delete a previously saved persistent memory by scope and name."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["user", "project"],
                        "description": "Scope of the memory to delete (defaults to 'project')"
                    },
                    "name": { "type": "string", "description": "Memory identifier to remove" }
                },
                "required": ["name"]
            }),
            read_only: false,
        }
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let scope_raw = input
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("project");
        let scope = MemoryScope::from_str(scope_raw).map_err(ToolError::InvalidInput)?;
        let name = required_str(&input, "name")?;

        let deleted = self
            .store
            .delete_memory(scope, name)
            .map_err(ToolError::Execution)?;
        if deleted {
            Ok(ToolOutput::text(format!(
                "Deleted {} memory '{name}'",
                scope.as_str()
            )))
        } else {
            Ok(ToolOutput::text(format!(
                "No {} memory named '{name}' was found",
                scope.as_str()
            )))
        }
    }
}

fn required_str<'a>(input: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolError::InvalidInput(format!("missing required string field '{key}'")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use perturn_protocol::TurnMode;
    use tempfile::tempdir;

    #[test]
    fn memory_save_list_render_and_forget() {
        let home = tempdir().expect("home");
        let ws = tempdir().expect("ws");
        let store = MemoryStore::new(home.path(), ws.path());

        assert_eq!(store.list_memories().len(), 0);
        assert_eq!(store.render_prompt_index(), "");

        let m1 = store
            .save_memory(
                MemoryScope::User,
                "editor-prefs",
                MemoryKind::User,
                "Prefers concise diffs",
                "Keep responses short and avoid noisy comments.",
            )
            .expect("save user memory");
        assert!(m1.path.is_file());

        let m2 = store
            .save_memory(
                MemoryScope::Project,
                "test-runner",
                MemoryKind::Project,
                "Use cargo test --workspace",
                "Always run the full workspace suite before merging.",
            )
            .expect("save project memory");
        assert!(m2.path.is_file());

        let listed = store.list_memories();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "editor-prefs");
        assert_eq!(listed[1].name, "test-runner");

        let index = store.render_prompt_index();
        assert!(index.contains("## Persistent Memories"));
        assert!(index.contains("[user/user] **editor-prefs**: Prefers concise diffs"));
        assert!(index.contains("[project/project] **test-runner**: Use cargo test --workspace"));
        assert!(index.len() <= MAX_MEMORY_INDEX_BYTES);

        assert!(
            store
                .delete_memory(MemoryScope::Project, "test-runner")
                .expect("delete")
        );
        assert!(
            !store
                .delete_memory(MemoryScope::Project, "test-runner")
                .expect("delete missing")
        );
        assert_eq!(store.list_memories().len(), 1);
    }

    #[test]
    fn memory_index_is_strictly_bounded_to_8_kib() {
        let home = tempdir().expect("home");
        let ws = tempdir().expect("ws");
        let store = MemoryStore::new(home.path(), ws.path());

        let long_desc = "x".repeat(180);
        let long_body = "y".repeat(300);
        for i in 0..45 {
            store
                .save_memory(
                    MemoryScope::Project,
                    &format!("mem-{i:02}"),
                    MemoryKind::Reference,
                    &long_desc,
                    &long_body,
                )
                .expect("save");
        }

        let index = store.render_prompt_index();
        assert!(index.len() <= MAX_MEMORY_INDEX_BYTES);
        assert!(index.contains("truncated at 8 KiB"));
    }

    #[tokio::test]
    async fn memory_tools_execute_end_to_end() {
        let home = tempdir().expect("home");
        let ws = tempdir().expect("ws");
        let store = Arc::new(MemoryStore::new(home.path(), ws.path()));
        let ctx = ToolContext::new(ws.path().to_path_buf(), TurnMode::Agent);

        let save_tool = MemorySaveTool::new(Arc::clone(&store));
        let res = save_tool
            .execute(
                json!({
                    "scope": "project",
                    "name": "lint-rule",
                    "kind": "feedback",
                    "description": "No unsafe code allowed",
                    "body": "The workspace denies unsafe_code in Cargo.toml."
                }),
                &ctx,
            )
            .await
            .expect("memory_save");
        assert!(!res.is_error);
        assert_eq!(store.list_memories().len(), 1);

        let forget_tool = MemoryForgetTool::new(Arc::clone(&store));
        let del = forget_tool
            .execute(json!({"scope": "project", "name": "lint-rule"}), &ctx)
            .await
            .expect("memory_forget");
        assert!(!del.is_error);
        assert_eq!(store.list_memories().len(), 0);
    }
}
