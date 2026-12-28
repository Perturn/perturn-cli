//! Multi-line terminal composer with cursor navigation, input history,
//! `/` slash-command autocomplete, and `@` workspace file path completion.

use std::path::Path;

use ignore::WalkBuilder;

/// One built-in TUI slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/model",
        usage: "/model [name]",
        description: "Open model picker menu or switch with live autocomplete",
    },
    SlashCommand {
        name: "/mcp",
        usage: "/mcp [list|add|auth|tools|approve|proxy|trust|reload]",
        description: "Manage MCP servers, Perturn MCP proxy, auth, and tool approvals",
    },
    SlashCommand {
        name: "/plugins",
        usage: "/plugins [list|install|enable|disable|approve|remove|reload]",
        description: "Manage installed plugins, official packs, hooks, and SHA-256 pins",
    },
    SlashCommand {
        name: "/mode",
        usage: "/mode agent|ask|plan|edit <files...>",
        description: "Switch turn mode (agent, read-only ask/plan, or scoped edit)",
    },
    SlashCommand {
        name: "/plan",
        usage: "/plan",
        description: "Toggle read-only Plan Mode (research and propose plan before editing)",
    },
    SlashCommand {
        name: "/rewind",
        usage: "/rewind",
        description: "Rewind workspace files and conversation back to an earlier checkpoint",
    },
    SlashCommand {
        name: "/memory",
        usage: "/memory",
        description: "Inspect persisted cross-session user and project memories",
    },
    SlashCommand {
        name: "/tasks",
        usage: "/tasks [kill <id>]",
        description: "List or stop running background tasks and watchers",
    },
    SlashCommand {
        name: "/diff",
        usage: "/diff",
        description: "Show live uncommitted workspace git diff summary",
    },
    SlashCommand {
        name: "/router",
        usage: "/router",
        description: "Show Perturn router model decisions, tiers, and estimated savings",
    },
    SlashCommand {
        name: "/init",
        usage: "/init",
        description: "Inspect the repository and generate a tailored AGENTS.md",
    },
    SlashCommand {
        name: "/review",
        usage: "/review [base-ref]",
        description: "Review uncommitted changes (or diff against base-ref)",
    },
    SlashCommand {
        name: "/batch",
        usage: "/batch <goal>",
        description: "Decompose a task across parallel isolated git worktree agents",
    },
    SlashCommand {
        name: "/worktree",
        usage: "/worktree [list|create|diff|merge|remove|prune]",
        description: "Inspect, create, diff, merge, or prune isolated git worktrees",
    },
    SlashCommand {
        name: "/effort",
        usage: "/effort [off|low|medium|high|max]",
        description: "Set or cycle reasoning effort / thinking budget (Shift+Tab)",
    },
    SlashCommand {
        name: "/sandbox",
        usage: "/sandbox [off|read-only|workspace-write|workspace-offline]",
        description: "Set or cycle OS shell command sandbox isolation mode",
    },
    SlashCommand {
        name: "/graphics",
        usage: "/graphics [auto|kitty|iterm2|sixel|half-block]",
        description: "Show or switch inline terminal graphics protocol",
    },
    SlashCommand {
        name: "/fork",
        usage: "/fork [title]",
        description: "Branch the current SQLite session into a new fork",
    },
    SlashCommand {
        name: "/export",
        usage: "/export [path.md]",
        description: "Export the current session transcript to Markdown",
    },
    SlashCommand {
        name: "/new",
        usage: "/new",
        description: "Start a fresh persisted session",
    },
    SlashCommand {
        name: "/resume",
        usage: "/resume",
        description: "Pick and resume a recent session from ~/.perturn/sessions.db",
    },
    SlashCommand {
        name: "/sessions",
        usage: "/sessions",
        description: "List recent sessions in the transcript",
    },
    SlashCommand {
        name: "/compact",
        usage: "/compact",
        description: "Summarize older turns to free context window space",
    },
    SlashCommand {
        name: "/context",
        usage: "/context",
        description: "Show prompt anatomy byte & token breakdown (system/rules/tools/history)",
    },
    SlashCommand {
        name: "/cost",
        usage: "/cost",
        description: "Display session token usage and cost breakdown",
    },
    SlashCommand {
        name: "/clear",
        usage: "/clear",
        description: "Clear the viewport and start a new session",
    },
    SlashCommand {
        name: "/theme",
        usage: "/theme [dark|light]",
        description: "Switch or toggle between dark and light color themes",
    },
    SlashCommand {
        name: "/thinking",
        usage: "/thinking",
        description: "Toggle expanded thinking blocks (Ctrl+T)",
    },
    SlashCommand {
        name: "/tools",
        usage: "/tools",
        description: "Toggle expanded tool cards and inline diffs (Ctrl+O)",
    },
    SlashCommand {
        name: "/help",
        usage: "/help",
        description: "Show keyboard shortcuts, slash commands, and ! shell escape",
    },
    SlashCommand {
        name: "/exit",
        usage: "/exit",
        description: "Exit Perturn TUI",
    },
];

pub const MCP_SUBCOMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/mcp list",
        usage: "/mcp list",
        description: "List configured MCP servers and Perturn MCP proxy status",
    },
    SlashCommand {
        name: "/mcp add",
        usage: "/mcp add <name> --url <url> | --command <cmd>",
        description: "Add a Streamable HTTP or stdio MCP server live",
    },
    SlashCommand {
        name: "/mcp auth",
        usage: "/mcp auth <server> [--token <bearer>]",
        description: "Authenticate an MCP server (OAuth 2.1, Bearer, or Perturn Portal)",
    },
    SlashCommand {
        name: "/mcp tools",
        usage: "/mcp tools [server]",
        description: "List discovered MCP tools, SHA-256 pin status, and approval policy",
    },
    SlashCommand {
        name: "/mcp approve",
        usage: "/mcp approve <server|tool> [allow|ask|deny]",
        description: "Approve/re-pin MCP tools and set Allow, Ask, or Deny policy",
    },
    SlashCommand {
        name: "/mcp proxy",
        usage: "/mcp proxy [on|off|status]",
        description: "Enable, disable, or inspect Perturn's native MCP Gateway proxy",
    },
    SlashCommand {
        name: "/mcp trust",
        usage: "/mcp trust",
        description: "Trust current workspace's .perturn/mcp.json & plugins (pinned by SHA-256)",
    },
    SlashCommand {
        name: "/mcp remove",
        usage: "/mcp remove <name>",
        description: "Remove an MCP server and clear its stored credentials",
    },
    SlashCommand {
        name: "/mcp reload",
        usage: "/mcp reload",
        description: "Reconnect all MCP servers and refresh the tool catalog",
    },
];

/// Active inline completion popup derived from current composer cursor state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionPopup {
    Slash { items: Vec<SlashCommand> },
    Models { query: String, items: Vec<String> },
    Files { query: String, items: Vec<String> },
}

/// Multi-line UTF-8-safe text editor with command history.
#[derive(Debug, Clone)]
pub struct Composer {
    lines: Vec<String>,
    row: usize,
    col: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    draft_before_history: String,
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

impl Composer {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            history: Vec::new(),
            history_idx: None,
            draft_before_history: String::new(),
        }
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub const fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn set_text(&mut self, value: &str) {
        self.lines = value.split('\n').map(ToString::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].chars().count();
        self.history_idx = None;
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push(String::new());
        self.row = 0;
        self.col = 0;
        self.history_idx = None;
    }

    pub fn push_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_string());
            if self.history.len() > 200 {
                self.history.remove(0);
            }
        }
        self.history_idx = None;
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            self.newline();
            return;
        }
        let line = &mut self.lines[self.row];
        let byte_idx = char_to_byte_index(line, self.col);
        line.insert(byte_idx, ch);
        self.col += 1;
        self.history_idx = None;
    }

    pub fn insert_str(&mut self, text: &str) {
        for ch in text.chars() {
            if ch != '\r' {
                self.insert_char(ch);
            }
        }
    }

    pub fn newline(&mut self) {
        let line = &mut self.lines[self.row];
        let byte_idx = char_to_byte_index(line, self.col);
        let tail = line.split_off(byte_idx);
        self.row += 1;
        self.lines.insert(self.row, tail);
        self.col = 0;
        self.history_idx = None;
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            let line = &mut self.lines[self.row];
            let end = char_to_byte_index(line, self.col);
            let start = char_to_byte_index(line, self.col - 1);
            line.replace_range(start..end, "");
            self.col -= 1;
        } else if self.row > 0 {
            let current = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].chars().count();
            self.lines[self.row].push_str(&current);
        }
        self.history_idx = None;
    }

    pub fn delete(&mut self) {
        let line_len = self.lines[self.row].chars().count();
        if self.col < line_len {
            let line = &mut self.lines[self.row];
            let start = char_to_byte_index(line, self.col);
            let end = char_to_byte_index(line, self.col + 1);
            line.replace_range(start..end, "");
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
        self.history_idx = None;
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines[self.row].chars().count();
        }
    }

    pub fn move_right(&mut self) {
        let line_len = self.lines[self.row].chars().count();
        if self.col < line_len {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up_or_history(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(self.lines[self.row].chars().count());
        } else {
            self.history_prev();
        }
    }

    pub fn move_down_or_history(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(self.lines[self.row].chars().count());
        } else {
            self.history_next();
        }
    }

    pub fn move_home(&mut self) {
        self.col = 0;
    }

    pub fn move_end(&mut self) {
        self.col = self.lines[self.row].chars().count();
    }

    pub fn kill_to_start(&mut self) {
        let line = &mut self.lines[self.row];
        let byte_idx = char_to_byte_index(line, self.col);
        line.replace_range(..byte_idx, "");
        self.col = 0;
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_idx {
            None => {
                self.draft_before_history = self.text();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        let entry = self.history[next_idx].clone();
        self.set_text(&entry);
        self.history_idx = Some(next_idx);
    }

    pub fn history_next(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            let draft = self.draft_before_history.clone();
            self.set_text(&draft);
            self.history_idx = None;
        } else {
            let next_idx = idx + 1;
            let entry = self.history[next_idx].clone();
            self.set_text(&entry);
            self.history_idx = Some(next_idx);
        }
    }

    /// Computes any active inline `/` slash-command, `/model <query>`, or `@` workspace file popup.
    pub fn active_completion(
        &self,
        workspace_files: &[String],
        available_models: &[String],
    ) -> Option<CompletionPopup> {
        if self.lines.len() == 1 && self.row == 0 {
            let line = &self.lines[0];
            if let Some(rest) = line.strip_prefix("/model ") {
                let query = rest.trim();
                let items =
                    filter_ranked_models(available_models, query, available_models.len().max(1));
                if !items.is_empty() {
                    return Some(CompletionPopup::Models {
                        query: query.to_string(),
                        items,
                    });
                }
            }
            if let Some(rest) = line.strip_prefix("/mcp ") {
                let needle = format!("/mcp {}", rest.trim_start().to_ascii_lowercase());
                if !rest.trim_start().contains(char::is_whitespace) {
                    let items: Vec<SlashCommand> = MCP_SUBCOMMANDS
                        .iter()
                        .copied()
                        .filter(|cmd| cmd.name.starts_with(&needle))
                        .collect();
                    if !items.is_empty() {
                        return Some(CompletionPopup::Slash { items });
                    }
                }
            }
            if line.starts_with('/') && !line.contains(char::is_whitespace) {
                let needle = line.to_ascii_lowercase();
                let items: Vec<SlashCommand> = SLASH_COMMANDS
                    .iter()
                    .copied()
                    .filter(|cmd| cmd.name.starts_with(&needle))
                    .collect();
                if !items.is_empty() {
                    return Some(CompletionPopup::Slash { items });
                }
            }
        }

        // `@` file picker triggers on the token immediately preceding the cursor.
        let line = &self.lines[self.row];
        let byte_cursor = char_to_byte_index(line, self.col);
        let prefix = &line[..byte_cursor];
        let token_start = prefix
            .char_indices()
            .rfind(|&(_, ch)| ch.is_whitespace())
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        let token = &prefix[token_start..];
        if let Some(query) = token.strip_prefix('@') {
            let q_lower = query.to_ascii_lowercase();
            let mut matches: Vec<String> = workspace_files
                .iter()
                .filter(|path| {
                    if q_lower.is_empty() {
                        true
                    } else {
                        path.to_ascii_lowercase().contains(&q_lower)
                    }
                })
                .take(8)
                .cloned()
                .collect();
            // Sort prefix matches ahead of substring matches for snappier picks.
            if !q_lower.is_empty() {
                matches.sort_by_key(|p| {
                    let lower = p.to_ascii_lowercase();
                    let starts = usize::from(!lower.starts_with(&q_lower));
                    (starts, p.len())
                });
            }
            if !matches.is_empty() {
                return Some(CompletionPopup::Files {
                    query: query.to_string(),
                    items: matches,
                });
            }
        }

        None
    }

    /// Applies a selected slash command or `@path` completion directly into the composer.
    pub fn apply_completion(&mut self, popup: &CompletionPopup, index: usize) -> bool {
        match popup {
            CompletionPopup::Slash { items } => {
                let Some(cmd) = items.get(index) else {
                    return false;
                };
                let needs_arg = matches!(
                    cmd.name,
                    "/model"
                        | "/mode"
                        | "/theme"
                        | "/sandbox"
                        | "/graphics"
                        | "/effort"
                        | "/fork"
                        | "/export"
                        | "/review"
                        | "/batch"
                        | "/worktree"
                        | "/tasks"
                        | "/mcp"
                        | "/mcp add"
                        | "/mcp auth"
                        | "/mcp approve"
                        | "/mcp remove"
                        | "/mcp proxy"
                        | "/plugins"
                );
                let text = if needs_arg {
                    format!("{} ", cmd.name)
                } else {
                    cmd.name.to_string()
                };
                self.set_text(&text);
                true
            }
            CompletionPopup::Models { items, .. } => {
                let Some(model) = items.get(index) else {
                    return false;
                };
                self.set_text(&format!("/model {model}"));
                true
            }
            CompletionPopup::Files { items, .. } => {
                let Some(path) = items.get(index) else {
                    return false;
                };
                let line = &mut self.lines[self.row];
                let byte_cursor = char_to_byte_index(line, self.col);
                let token_start = line[..byte_cursor]
                    .char_indices()
                    .rfind(|&(_, ch)| ch.is_whitespace())
                    .map_or(0, |(idx, ch)| idx + ch.len_utf8());
                let replacement = format!("@{path} ");
                line.replace_range(token_start..byte_cursor, &replacement);
                let new_byte_cursor = token_start + replacement.len();
                self.col = line[..new_byte_cursor].chars().count();
                true
            }
        }
    }
}

/// Ranks available models by prefix match first, then contiguous substring match anywhere
/// in the model name, then multi-token substring match (every whitespace-separated token
/// present anywhere in the model name), preserving original catalog order for ties.
pub fn filter_ranked_models(models: &[String], query: &str, max_items: usize) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return models.iter().take(max_items).cloned().collect();
    }
    let tokens: Vec<&str> = q.split_whitespace().collect();
    let mut ranked: Vec<(u8, usize, &String)> = models
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            let lower = m.to_ascii_lowercase();
            let short = lower.rsplit('/').next().unwrap_or(&lower);
            if lower.starts_with(&q) || short.starts_with(&q) {
                Some((0, idx, m))
            } else if lower.contains(&q) {
                Some((1, idx, m))
            } else if tokens.len() > 1 && tokens.iter().all(|t| lower.contains(t)) {
                Some((2, idx, m))
            } else {
                None
            }
        })
        .collect();
    ranked.sort_by_key(|&(tier, idx, _)| (tier, idx));
    ranked
        .into_iter()
        .take(max_items)
        .map(|(_, _, m)| m.clone())
        .collect()
}

/// Walks `workspace` respecting `.gitignore` and returns up to `max_files` relative paths
/// sorted alphabetically for fast `@` file picking.
pub fn scan_workspace_files(workspace: &Path, max_files: usize) -> Vec<String> {
    let mut files = Vec::new();
    let walker = WalkBuilder::new(workspace)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| entry.file_name().to_str() != Some(".git"))
        .build();

    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_file())
            && let Ok(rel) = entry.path().strip_prefix(workspace)
        {
            let norm = rel.to_string_lossy().replace('\\', "/");
            if !norm.is_empty() {
                files.push(norm);
                if files.len() >= max_files {
                    break;
                }
            }
        }
    }
    files.sort();
    files
}

fn char_to_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_handles_multiline_editing_and_history() {
        let mut c = Composer::new();
        c.insert_str("hello");
        c.newline();
        c.insert_str("world");
        assert_eq!(c.text(), "hello\nworld");
        assert_eq!(c.cursor(), (1, 5));

        c.backspace();
        assert_eq!(c.text(), "hello\nworl");
        c.push_history(&c.text());
        c.clear();
        assert!(c.is_empty());

        c.history_prev();
        assert_eq!(c.text(), "hello\nworl");
        c.history_next();
        assert!(c.is_empty());
    }

    #[test]
    fn composer_completes_slash_and_at_file_tokens() {
        let mut c = Composer::new();
        let files = vec![
            "Cargo.toml".to_string(),
            "crates/perturn-tui/src/app.rs".to_string(),
            "crates/perturn-tui/src/render.rs".to_string(),
        ];

        let models = vec![
            "auto".to_string(),
            "anthropic/claude-sonnet-4".to_string(),
            "openai/gpt-5".to_string(),
        ];

        c.set_text("/mo");
        let popup = c.active_completion(&files, &models).expect("slash popup");
        assert!(matches!(popup, CompletionPopup::Slash { .. }));
        assert!(c.apply_completion(&popup, 0));
        assert!(c.text().starts_with("/mod"));

        c.set_text("/model son");
        let model_popup = c.active_completion(&files, &models).expect("model popup");
        assert!(matches!(model_popup, CompletionPopup::Models { .. }));
        assert!(c.apply_completion(&model_popup, 0));
        assert_eq!(c.text(), "/model anthropic/claude-sonnet-4");

        c.set_text("check @render");
        let file_popup = c.active_completion(&files, &models).expect("file popup");
        assert!(matches!(file_popup, CompletionPopup::Files { .. }));
        assert!(c.apply_completion(&file_popup, 0));
        assert_eq!(c.text(), "check @crates/perturn-tui/src/render.rs ");
    }

    #[test]
    fn composer_handles_non_ascii_whitespace_without_panic() {
        let mut c = Composer::new();
        let files = vec![
            "crates/perturn-tui/src/app.rs".to_string(),
            "crates/perturn-tui/src/render.rs".to_string(),
        ];
        let models = vec!["auto".to_string(), "openai/gpt-5".to_string()];

        // U+00A0 NBSP and U+3000 CJK ideographic space before `/model` must never panic.
        c.set_text("\u{00A0}/model");
        assert!(c.active_completion(&files, &models).is_none());
        c.set_text("\u{3000}/model");
        assert!(c.active_completion(&files, &models).is_none());

        // U+00A0 NBSP before `@file` completes cleanly in both active_completion and apply_completion.
        c.set_text("check\u{00A0}@render");
        let nbsp_popup = c
            .active_completion(&files, &models)
            .expect("file popup after NBSP");
        assert!(matches!(nbsp_popup, CompletionPopup::Files { .. }));
        assert!(c.apply_completion(&nbsp_popup, 0));
        assert_eq!(c.text(), "check\u{00A0}@crates/perturn-tui/src/render.rs ");

        // U+3000 CJK space before `@file` completes cleanly without UTF-8 slicing panic.
        c.set_text("確認\u{3000}@app");
        let cjk_popup = c
            .active_completion(&files, &models)
            .expect("file popup after CJK space");
        assert!(matches!(cjk_popup, CompletionPopup::Files { .. }));
        assert!(c.apply_completion(&cjk_popup, 0));
        assert_eq!(c.text(), "確認\u{3000}@crates/perturn-tui/src/app.rs ");
    }
}
