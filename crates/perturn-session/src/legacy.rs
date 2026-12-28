//! Read-only importer for legacy `~/.perturn/sessions/` `pi-coding-agent` JSONL session files.
//!
//! Never modifies or deletes legacy files — parses compatible entries into canonical
//! [`perturn_protocol::Message`] records in [`SqliteSessionStore`].

use std::fs;
use std::path::Path;

use perturn_protocol::{ContentBlock, Message, Role, ToolResultContent};
use serde_json::Value;

use crate::{SessionError, SessionSummary, SqliteSessionStore};

/// Result summary for importing one or more legacy JSONL files.
#[derive(Debug, Clone, Default)]
pub struct LegacyImportReport {
    pub files_scanned: usize,
    pub sessions_imported: usize,
    pub messages_imported: usize,
    pub skipped_files: usize,
}

/// Imports a single legacy `pi` JSONL session file into `store`.
/// Returns `Ok(None)` if the file contains no recognizable messages.
pub fn import_legacy_pi_file(
    store: &SqliteSessionStore,
    path: &Path,
) -> Result<Option<(SessionSummary, usize)>, SessionError> {
    let raw = fs::read_to_string(path)?;
    let mut workspace = String::new();
    let mut title = String::new();
    let mut model = "legacy/pi".to_string();
    let mut messages: Vec<Message> = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let entry_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        if entry_type == "session" {
            if let Some(cwd) = val.get("cwd").and_then(Value::as_str) {
                workspace = cwd.to_string();
            }
            if let Some(name) = val
                .get("name")
                .or_else(|| val.get("title"))
                .and_then(Value::as_str)
            {
                title = name.to_string();
            }
            continue;
        }
        if entry_type == "model_change" {
            let prov = val
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("perturn");
            if let Some(mid) = val.get("modelId").and_then(Value::as_str) {
                model = format!("{prov}/{mid}");
            }
            continue;
        }

        // `pi` wraps messages either directly or under `{ "type": "message", "message": { ... } }`.
        let msg_val = if entry_type == "message" {
            val.get("message").unwrap_or(&val)
        } else {
            &val
        };

        if let Some(msg) = parse_legacy_message(msg_val) {
            if title.is_empty() && msg.role == Role::User {
                title = msg
                    .content
                    .iter()
                    .find_map(|b| match b {
                        ContentBlock::Text { text } => Some(
                            text.lines()
                                .next()
                                .unwrap_or("")
                                .trim()
                                .chars()
                                .take(72)
                                .collect::<String>(),
                        ),
                        _ => None,
                    })
                    .unwrap_or_default();
            }
            messages.push(msg);
        }
    }

    if messages.is_empty() {
        return Ok(None);
    }

    if workspace.is_empty() {
        workspace = path
            .parent()
            .map_or_else(|| ".".to_string(), |p| p.to_string_lossy().into_owned());
    }
    if title.is_empty() {
        title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Imported session")
            .to_string();
    }

    let summary = store.create_session(&workspace, &format!("{title} [legacy]"), &model, None)?;
    for msg in &messages {
        store.append_message(summary.id, msg, None)?;
    }
    Ok(Some((summary, messages.len())))
}

/// Recursively scans `dir` for `*.jsonl` legacy `pi` session files and imports them read-only.
pub fn import_legacy_pi_dir(
    store: &SqliteSessionStore,
    dir: &Path,
) -> Result<LegacyImportReport, SessionError> {
    let mut report = LegacyImportReport::default();
    if !dir.exists() {
        return Ok(report);
    }
    walk_jsonl(store, dir, &mut report)?;
    Ok(report)
}

fn walk_jsonl(
    store: &SqliteSessionStore,
    dir: &Path,
    report: &mut LegacyImportReport,
) -> Result<(), SessionError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            walk_jsonl(store, &path, report)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            report.files_scanned += 1;
            match import_legacy_pi_file(store, &path) {
                Ok(Some((_, count))) => {
                    report.sessions_imported += 1;
                    report.messages_imported += count;
                }
                Ok(None) | Err(_) => {
                    report.skipped_files += 1;
                }
            }
        }
    }
    Ok(())
}

fn parse_legacy_message(val: &Value) -> Option<Message> {
    let role_str = val.get("role").and_then(Value::as_str)?;
    let role = match role_str {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" | "toolResult" => Role::Tool,
        "system" => Role::System,
        _ => return None,
    };

    // Tool result entries in pi carry top-level `toolCallId` + `content` + `isError`.
    if role == Role::Tool {
        let tool_use_id = val
            .get("toolCallId")
            .or_else(|| val.get("tool_use_id"))
            .and_then(Value::as_str)
            .unwrap_or("legacy_tool")
            .to_string();
        let is_error = val
            .get("isError")
            .or_else(|| val.get("is_error"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = extract_plain_text(val.get("content"));
        return Some(Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id,
                content: vec![ToolResultContent::Text { text }],
                is_error,
            }],
            timestamp: None,
        });
    }

    let mut blocks = Vec::new();
    match val.get("content") {
        Some(Value::String(s)) if !s.is_empty() => {
            blocks.push(ContentBlock::Text { text: s.clone() });
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(t) = item.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            blocks.push(ContentBlock::Text {
                                text: t.to_string(),
                            });
                        }
                    }
                    "thinking" => {
                        if let Some(t) = item
                            .get("thinking")
                            .or_else(|| item.get("text"))
                            .and_then(Value::as_str)
                        {
                            blocks.push(ContentBlock::Thinking {
                                text: t.to_string(),
                                signature: item
                                    .get("thinkingSignature")
                                    .or_else(|| item.get("signature"))
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                            });
                        }
                    }
                    "toolCall" | "tool_use" => {
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("legacy_call")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_string();
                        let input = item
                            .get("arguments")
                            .or_else(|| item.get("input"))
                            .cloned()
                            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                        blocks.push(ContentBlock::ToolUse { id, name, input });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if blocks.is_empty() {
        return None;
    }

    Some(Message {
        role,
        content: blocks,
        timestamp: None,
    })
}

fn extract_plain_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn imports_legacy_pi_jsonl_directory_read_only() {
        let dir = tempdir().expect("tempdir");
        let sub = dir.path().join("project_a");
        fs::create_dir_all(&sub).expect("mkdir");
        let jsonl = concat!(
            "{\"type\":\"session\",\"cwd\":\"/repo/demo\",\"title\":\"Fix build\"}\n",
            "{\"type\":\"model_change\",\"provider\":\"perturn\",\"modelId\":\"auto\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Check Cargo.toml\"}]}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"reading file\"},{\"type\":\"toolCall\",\"id\":\"tc1\",\"name\":\"read\",\"arguments\":{\"path\":\"Cargo.toml\"}}]}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"toolResult\",\"toolCallId\":\"tc1\",\"content\":[{\"type\":\"text\",\"text\":\"[workspace]\"}],\"isError\":false}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Looks good.\"}]}}\n"
        );
        let file = sub.join("session-1.jsonl");
        fs::write(&file, jsonl).expect("write jsonl");

        let store = SqliteSessionStore::open_in_memory().expect("db");
        let report = import_legacy_pi_dir(&store, dir.path()).expect("import");
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.sessions_imported, 1);
        assert_eq!(report.messages_imported, 4);

        let sessions = store.list_sessions(None, 10).expect("list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].model, "perturn/auto");
        assert!(sessions[0].title.contains("Fix build"));
        let entries = store
            .list_entries(sessions[0].id, None, None)
            .expect("entries");
        assert_eq!(entries.len(), 4);
        assert!(file.exists(), "legacy file must not be removed");
    }
}
