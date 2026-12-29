//! Perturn router identity & workspace context header derivation.
//!
//! Derives `X-Omp-Session`, `X-Agentdox-Scope`, `X-Agentdox-Origin`, and
//! `X-Omp-Client-Ui: none` (when headless) so routed turns carry consistent session
//! and workspace metadata.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Derives a clean project scope slug from a workspace directory's basename.
pub fn derive_agentdox_scope(workspace: &Path) -> Option<String> {
    let name = workspace.file_name()?.to_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let slug: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-').to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Derives a normalized `host/owner/repo` origin slug from `.git/config`'s `[remote "origin"]`.
pub fn derive_workspace_origin(workspace: &Path) -> Option<String> {
    let git_dir = workspace.join(".git");
    let config_path = if git_dir.is_file() {
        // Worktree / submodule `.git` file pointing to `gitdir: <path>`.
        let content = fs::read_to_string(&git_dir).ok()?;
        let rel = content
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))?
            .trim();
        let resolved = if Path::new(rel).is_absolute() {
            Path::new(rel).to_path_buf()
        } else {
            workspace.join(rel)
        };
        resolved.join("config")
    } else {
        git_dir.join("config")
    };

    let text = fs::read_to_string(config_path).ok()?;
    let mut in_origin = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if in_origin
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            return normalize_git_origin(v.trim());
        }
    }
    None
}

fn normalize_git_origin(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_end_matches('/').trim_end_matches(".git");
    // SCP-like SSH: `git@github.com:owner/repo`
    if let Some((_, rest)) = cleaned.split_once('@')
        && !cleaned.contains("://")
        && let Some((host, path)) = rest.split_once(':')
    {
        return Some(format!(
            "{}/{}",
            host.to_ascii_lowercase(),
            path.trim_start_matches('/')
        ));
    }
    // Standard URL: `https://github.com/owner/repo` or `ssh://git@github.com/owner/repo`
    if let Some((_, after_scheme)) = cleaned.split_once("://") {
        let without_user = after_scheme
            .split_once('@')
            .map_or(after_scheme, |(_, r)| r);
        let (host, path) = without_user.split_once('/')?;
        return Some(format!(
            "{}/{}",
            host.to_ascii_lowercase(),
            path.trim_start_matches('/')
        ));
    }
    None
}

/// Subagent metadata forwarded to the Perturn router (`X-Omp-Subagent*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentHeaderMeta {
    pub parent_session_id: String,
    pub effort: String,
}

/// Builds the Perturn router headers for one session turn.
pub fn perturn_router_headers(
    session_id: &str,
    workspace: &Path,
    headless: bool,
) -> BTreeMap<String, String> {
    perturn_router_headers_full(session_id, workspace, headless, None)
}

/// Builds the Perturn router headers including optional subagent attribution headers.
pub fn perturn_router_headers_full(
    session_id: &str,
    workspace: &Path,
    headless: bool,
    subagent: Option<&SubagentHeaderMeta>,
) -> BTreeMap<String, String> {
    perturn_router_headers_with_chat(session_id, workspace, headless, subagent, false)
}

/// Builds the Perturn router headers, omitting `X-Agentdox-Scope` and `X-Agentdox-Origin`
/// in Chat sessions (`chat = true`) so Chat never attaches to a project's memory or scope.
pub fn perturn_router_headers_with_chat(
    session_id: &str,
    workspace: &Path,
    headless: bool,
    subagent: Option<&SubagentHeaderMeta>,
    chat: bool,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if !session_id.is_empty() {
        headers.insert("X-Omp-Session".to_string(), session_id.to_string());
    }
    if !chat {
        if let Some(scope) = derive_agentdox_scope(workspace) {
            headers.insert("X-Agentdox-Scope".to_string(), scope);
        }
        if let Some(origin) = derive_workspace_origin(workspace) {
            headers.insert("X-Agentdox-Origin".to_string(), origin);
        }
    }
    if headless {
        headers.insert("X-Omp-Client-Ui".to_string(), "none".to_string());
    }
    if let Some(sub) = subagent {
        headers.insert("X-Omp-Subagent".to_string(), "1".to_string());
        if !sub.parent_session_id.is_empty() {
            headers.insert(
                "X-Omp-Parent-Session".to_string(),
                sub.parent_session_id.clone(),
            );
        }
        if !sub.effort.is_empty() {
            headers.insert("X-Omp-Subagent-Effort".to_string(), sub.effort.clone());
        }
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_https_and_ssh_git_origins() {
        assert_eq!(
            normalize_git_origin("git@github.com:Perturn/perturn-cli.git").as_deref(),
            Some("github.com/Perturn/perturn-cli")
        );
        assert_eq!(
            normalize_git_origin("https://github.com/Perturn/perturn-cli.git").as_deref(),
            Some("github.com/Perturn/perturn-cli")
        );
    }

    #[test]
    fn derives_scope_slug_from_workspace() {
        assert_eq!(
            derive_agentdox_scope(Path::new("/work/My Project")).as_deref(),
            Some("my-project")
        );
    }

    #[test]
    fn chat_mode_omits_scope_and_origin_headers() {
        let headers = perturn_router_headers_with_chat(
            "sess-1",
            Path::new("/Users/me/.perturn/chat"),
            false,
            None,
            true,
        );
        assert_eq!(
            headers.get("X-Omp-Session").map(String::as_str),
            Some("sess-1")
        );
        assert!(!headers.contains_key("X-Agentdox-Scope"));
        assert!(!headers.contains_key("X-Agentdox-Origin"));
    }
}
