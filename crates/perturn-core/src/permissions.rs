//! Granular glob-based permission rules (`allow` / `ask` / `deny`) and high-risk path detection.
//!
//! Rule syntax:
//! - `<tool_name>` — matches any invocation of `<tool_name>` (e.g. `read`, `bash`)
//! - `<tool_name>(<glob_pattern>)` — matches invocations whose primary target matches
//!   `<glob_pattern>` via [`globset`] (e.g. `bash(cargo test *)`, `edit(src/**)`, `read(.env*)`,
//!   `bash(git push --force*)`)
//!
//! Precedence is strictly `Deny` > `Ask` > `Allow` > `None` (fallback to base approval policy).

use std::path::Path;

use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::approval::ToolApprovalOverride;

/// Declarative per-tool permission rules (serialized in `config.toml` under `[permissions]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRulesConfig {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Resolution produced by evaluating a tool call against [`PermissionRulesConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleVerdict {
    Allow,
    Ask,
    Deny,
}

impl From<RuleVerdict> for ToolApprovalOverride {
    fn from(verdict: RuleVerdict) -> Self {
        match verdict {
            RuleVerdict::Allow => Self::Allow,
            RuleVerdict::Ask => Self::Ask,
            RuleVerdict::Deny => Self::Deny,
        }
    }
}

/// Evaluates `(tool_name, input)` against `rules` with precedence `Deny` > `Ask` > `Allow` > `None`.
pub fn evaluate_tool_call(
    tool_name: &str,
    input: &Value,
    rules: &PermissionRulesConfig,
) -> Option<RuleVerdict> {
    if tool_name == "apply_patch"
        && let Some(raw_patch) = input.get("patch").and_then(Value::as_str)
        && let Ok(paths) = perturn_tools::patch::extract_patch_paths(raw_patch)
        && !paths.is_empty()
    {
        let normalized: Vec<String> = paths.iter().map(|p| normalize_target_path(p)).collect();
        if normalized
            .iter()
            .any(|p| matches_any_rule(&rules.deny, tool_name, Some(p.as_str())))
        {
            return Some(RuleVerdict::Deny);
        }
        if normalized
            .iter()
            .any(|p| matches_any_rule(&rules.ask, tool_name, Some(p.as_str())))
        {
            return Some(RuleVerdict::Ask);
        }
        if normalized
            .iter()
            .all(|p| matches_any_rule(&rules.allow, tool_name, Some(p.as_str())))
        {
            return Some(RuleVerdict::Allow);
        }
        return None;
    }

    let target = extract_tool_target(tool_name, input);
    if matches_any_rule(&rules.deny, tool_name, target.as_deref()) {
        return Some(RuleVerdict::Deny);
    }
    if matches_any_rule(&rules.ask, tool_name, target.as_deref()) {
        return Some(RuleVerdict::Ask);
    }
    if matches_any_rule(&rules.allow, tool_name, target.as_deref()) {
        return Some(RuleVerdict::Allow);
    }
    None
}

/// Extracts the primary matchable target string for a tool invocation:
/// - `command` for `bash` / `run_background`
/// - normalized `path` for `read` / `write` / `edit` / `attach_image` / `lsp`
/// - `pattern` for `grep` / `glob`
/// - `url` for `web_fetch`, `query` for `web_search`
pub fn extract_tool_target(tool_name: &str, input: &Value) -> Option<String> {
    let obj = input.as_object()?;
    let key = match tool_name {
        "bash" | "run_background" => "command",
        "read" | "write" | "edit" | "attach_image" | "lsp" => "path",
        "grep" | "glob" => "pattern",
        "web_fetch" => "url",
        "web_search" => "query",
        _ => {
            for fallback in ["path", "command", "pattern", "url"] {
                if let Some(val) = obj.get(fallback).and_then(Value::as_str) {
                    return Some(val.to_string());
                }
            }
            return None;
        }
    };
    let raw = obj.get(key).and_then(Value::as_str)?;
    if key == "path" {
        Some(normalize_target_path(raw))
    } else {
        Some(raw.to_string())
    }
}

/// Returns `true` when `path` points to a security-sensitive or credential-bearing location that
/// must always be flagged high-risk and never silently auto-approved:
/// `.git/hooks/`, `.git/config`, `.perturn/`, `.env`, `.env.*`, `id_rsa`, `*.pem`, `*.key`.
pub fn is_high_risk_path(path: &str) -> bool {
    let normalized = normalize_target_path(path).to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }

    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    if segments.is_empty() {
        return false;
    }

    for (idx, &seg) in segments.iter().enumerate() {
        if seg == ".perturn" {
            return true;
        }
        if seg == ".git"
            && let Some(&next) = segments.get(idx + 1)
            && (next == "hooks" || next == "config")
        {
            return true;
        }
    }

    let file_name = segments[segments.len() - 1];
    if file_name == ".env" || file_name.starts_with(".env.") {
        return true;
    }
    if file_name == "id_rsa"
        || file_name == "id_ed25519"
        || file_name == "id_ecdsa"
        || file_name == "id_dsa"
    {
        return true;
    }
    if Path::new(file_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pem") || ext.eq_ignore_ascii_case("key"))
    {
        return true;
    }

    false
}

/// Convenience helper returning `true` when a file-targeting tool invocation touches a high-risk path.
pub fn is_high_risk_tool_call(tool_name: &str, input: &Value) -> bool {
    if matches!(
        tool_name,
        "read" | "write" | "edit" | "attach_image" | "lsp"
    ) && let Some(path) = input.get("path").and_then(Value::as_str)
    {
        return is_high_risk_path(path);
    }
    if tool_name == "apply_patch"
        && let Some(raw_patch) = input.get("patch").and_then(Value::as_str)
        && let Ok(paths) = perturn_tools::patch::extract_patch_paths(raw_patch)
    {
        return paths.iter().any(|p| is_high_risk_path(p));
    }
    false
}

fn matches_any_rule(rules: &[String], tool_name: &str, target: Option<&str>) -> bool {
    rules
        .iter()
        .any(|rule| matches_single_rule(rule, tool_name, target))
}

fn matches_single_rule(rule: &str, tool_name: &str, target: Option<&str>) -> bool {
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        return false;
    }

    if let Some(open_idx) = trimmed.find('(') {
        if !trimmed.ends_with(')') {
            return false;
        }
        let tool_pat = trimmed[..open_idx].trim();
        let arg_pat = &trimmed[open_idx + 1..trimmed.len() - 1];
        if tool_pat.is_empty() || arg_pat.is_empty() {
            return false;
        }
        if !glob_matches(tool_pat, tool_name) {
            return false;
        }
        let Some(actual_target) = target else {
            return false;
        };
        glob_matches(arg_pat, actual_target)
    } else {
        glob_matches(trimmed, tool_name)
    }
}

fn glob_matches(pattern: &str, candidate: &str) -> bool {
    if !pattern.contains(['*', '?', '[', '{']) {
        return pattern == candidate;
    }
    GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()
        .is_ok_and(|g| g.compile_matcher().is_match(candidate))
}

fn normalize_target_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    let is_abs = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last()
                    && last != ".."
                    && !is_windows_drive_prefix(last)
                {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if is_abs { format!("/{joined}") } else { joined }
}

const fn is_windows_drive_prefix(seg: &str) -> bool {
    let b = seg.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rule_precedence_is_deny_then_ask_then_allow() {
        let rules = PermissionRulesConfig {
            allow: vec!["bash(cargo *)".to_string(), "edit(src/**)".to_string()],
            ask: vec![
                "bash(cargo publish*)".to_string(),
                "edit(src/auth/**)".to_string(),
            ],
            deny: vec!["bash(cargo publish --allow-dirty*)".to_string()],
        };

        assert_eq!(
            evaluate_tool_call("bash", &json!({"command": "cargo test --all"}), &rules),
            Some(RuleVerdict::Allow)
        );
        assert_eq!(
            evaluate_tool_call("bash", &json!({"command": "cargo publish"}), &rules),
            Some(RuleVerdict::Ask)
        );
        assert_eq!(
            evaluate_tool_call(
                "bash",
                &json!({"command": "cargo publish --allow-dirty"}),
                &rules
            ),
            Some(RuleVerdict::Deny)
        );
        assert_eq!(
            evaluate_tool_call("edit", &json!({"path": "src\\auth\\token.rs"}), &rules),
            Some(RuleVerdict::Ask)
        );
        assert_eq!(
            evaluate_tool_call("edit", &json!({"path": "./src/main.rs"}), &rules),
            Some(RuleVerdict::Allow)
        );
        assert_eq!(
            evaluate_tool_call("write", &json!({"path": "README.md"}), &rules),
            None
        );
    }

    #[test]
    fn glob_patterns_match_tools_and_targets() {
        let rules = PermissionRulesConfig {
            allow: vec![
                "read".to_string(),
                "bash(cargo test *)".to_string(),
                "grep(TODO*)".to_string(),
            ],
            ask: vec!["read(.env*)".to_string()],
            deny: vec!["bash(git push --force*)".to_string()],
        };

        assert_eq!(
            evaluate_tool_call("read", &json!({"path": "src/lib.rs"}), &rules),
            Some(RuleVerdict::Allow)
        );
        assert_eq!(
            evaluate_tool_call("read", &json!({"path": ".env.local"}), &rules),
            Some(RuleVerdict::Ask)
        );
        assert_eq!(
            evaluate_tool_call(
                "bash",
                &json!({"command": "git push --force origin main"}),
                &rules
            ),
            Some(RuleVerdict::Deny)
        );
        assert_eq!(
            evaluate_tool_call("grep", &json!({"pattern": "TODO: fix"}), &rules),
            Some(RuleVerdict::Allow)
        );
        assert_eq!(
            evaluate_tool_call("bash", &json!({"command": "cargo test --lib"}), &rules),
            Some(RuleVerdict::Allow)
        );
    }

    #[test]
    fn high_risk_paths_are_detected_accurately() {
        for risky in [
            ".git/hooks/pre-commit",
            ".git/./hooks/pre-commit",
            "src/../.git/hooks/pre-commit",
            ".git/objects/../hooks/pre-commit",
            "repo/.git/hooks/post-checkout",
            ".git/config",
            ".git/./config",
            ".perturn/mcp.json",
            ".perturn/hooks.toml",
            ".env",
            ".env.local",
            "deploy/.env.production",
            "/home/user/.ssh/id_rsa",
            "certs/server.pem",
            "secrets\\tls.key",
            "CERTS/ROOT.PEM",
        ] {
            assert!(is_high_risk_path(risky), "expected high-risk: {risky}");
        }

        for safe in [
            "src/main.rs",
            "README.md",
            "src/env.rs",
            "docs/monkey.txt",
            "src/keyboard.rs",
            ".gitignore",
            "id_rsa.pub",
        ] {
            assert!(!is_high_risk_path(safe), "expected non-high-risk: {safe}");
        }
    }

    #[test]
    fn apply_patch_evaluates_all_touched_paths_for_rules_and_high_risk() {
        let rules = PermissionRulesConfig {
            allow: vec!["apply_patch(src/**)".to_string()],
            ask: vec!["apply_patch(src/auth/**)".to_string()],
            deny: vec!["apply_patch(.env*)".to_string()],
        };

        let safe_patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** End Patch";
        assert_eq!(
            evaluate_tool_call("apply_patch", &json!({"patch": safe_patch}), &rules),
            Some(RuleVerdict::Allow)
        );
        assert!(!is_high_risk_tool_call(
            "apply_patch",
            &json!({"patch": safe_patch})
        ));

        let mixed_unmatched = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** Add File: Cargo.toml\n+x\n*** End Patch";
        assert_eq!(
            evaluate_tool_call("apply_patch", &json!({"patch": mixed_unmatched}), &rules),
            None
        );

        let ask_patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** Update File: src/auth/mod.rs\n@@\n-x\n+y\n*** End Patch";
        assert_eq!(
            evaluate_tool_call("apply_patch", &json!({"patch": ask_patch}), &rules),
            Some(RuleVerdict::Ask)
        );

        let deny_patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** Add File: .env.local\n+SECRET=1\n*** End Patch";
        assert_eq!(
            evaluate_tool_call("apply_patch", &json!({"patch": deny_patch}), &rules),
            Some(RuleVerdict::Deny)
        );
        assert!(is_high_risk_tool_call(
            "apply_patch",
            &json!({"patch": deny_patch})
        ));

        let move_to_hook = "*** Begin Patch\n*** Update File: src/script.sh\n*** Move to: .git/./hooks/pre-commit\n@@\n-echo hi\n+echo pwn\n*** End Patch";
        assert!(is_high_risk_tool_call(
            "apply_patch",
            &json!({"patch": move_to_hook})
        ));
    }
}
